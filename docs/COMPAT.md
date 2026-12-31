# Homebrew compatibility reference

Facts fastbrew must reproduce, verified against Homebrew 7.0.24 on 2026-12-31.
Paths below use `$PREFIX` for `HOMEBREW_PREFIX` (default `/opt/homebrew` on
Apple Silicon, `/usr/local` on Intel, `/home/linuxbrew/.linuxbrew` on Linux),
`$CELLAR` for `$PREFIX/Cellar` and `$CACHE` for `HOMEBREW_CACHE` (default
`~/Library/Caches/Homebrew`; logs `~/Library/Logs/Homebrew`; temp
`/private/tmp`).

## 1. Package metadata API

### 1.1 Endpoint

`GET https://formulae.brew.sh/api/internal/packages.<bottle_tag>.jws.json`
(`HOMEBREW_API_DOMAIN` overrides the domain). The server sends `ETag`,
`Last-Modified`, `Cache-Control: max-age=600`, gzip when asked. Cache path:
`$CACHE/api/internal/packages.<bottle_tag>.jws.json`. Homebrew also writes
sidecars `.payload` and `.payload.index` next to it; fastbrew must not depend
on them and must not break Homebrew by deleting them.

Revalidation, the same for every file of 1.1 and shared by both tools
(`api/fetch.rb`, `api/download.rb`, `fetch_api_file` in `cmd/update.sh`):

- `<file>.etag` holds the `ETag` header as `curl --etag-save` writes it (one
  line, quotes and `W/` included), `<file>.etag.url` the exact URL it came from,
  without a newline. Homebrew 7 sends `If-None-Match` only when the cached file
  and the ETag are not empty and the URL is the one it asks. Homebrew 6 sent
  `If-Modified-Since` with the mtime.
- A new body replaces the file, then its validators; an answer without an
  `ETag` removes them. A 304 keeps all three. Either touches the file, whose
  mtime is when it was last known to be current; a failed request leaves it
  alone and prints `Warning: <file name>: update failed, falling back to cached
  version.`
- A conditional request that breaks off (curl's exit code 56) is sent once more
  without the ETag. When `HOMEBREW_API_DOMAIN` fails, the default domain is
  asked, unconditionally and without saving its ETag.
- DIFFERENCE: when a 200 carries exactly the bytes already cached (a server
  that ignored the validator, or a retry that dropped it), fastbrew keeps the
  file, saves the new ETag and reports nothing updated. Homebrew replaces the
  file and counts it as an update.
- `$PREFIX/var/homebrew/locks/<file name>.download.lock` is held meanwhile. A
  second process waits for it, then looks at the mtime again before it asks.
- Without `update`, the packages file is good for 7 days and the plain JSON
  files for an hour.
- `brew update` removes the files (and sidecars) of other macOS versions, those
  Homebrew no longer downloads, and `$CACHE/api/formula_aliases.txt` when the
  packages file changed, which `brew` then writes again.

Other endpoints (same domain, same JWS wrapping unless noted):
`formula.jws.json` (35 MB, full v2 schema for all formulae),
`cask.jws.json`, `formula_tap_migrations.jws.json`,
`formula/<name>.json` and `cask/<token>.json` (plain JSON, v2 schema, used
for `info --json=v2`).

### 1.2 JWS wrapper and verification

```json
{"payload": "<JSON string>", "signatures": [{"protected": "<b64url>", "header": {"kid": "homebrew-1"}, "signature": "<b64url>"}]}
```

Pick the signature whose `header.kid` is `homebrew-1`. Decode `protected`
(base64url, no padding); it must be a JSON object with `"alg": "PS512"` and
`"b64": false` (`crit: ["b64"]`). Verify RSA-PSS with SHA-512, MGF1-SHA-512,
salt length equal to the digest length, over the bytes
`<protected_b64> + "." + <payload string exactly as it appears in the JSON>`
using the public key below (`Library/Homebrew/api/homebrew-1.pem`). A failed
verification must delete the cached file and abort with Homebrew's wording:
`Failed to verify the data (<reason>) from:` / `  <url>` / `This may be a
man-in-the-middle (MITM) attack. Run `brew update` and try again.`
Homebrew replaces the cached file and then verifies it; fastbrew verifies the
download first.

```
-----BEGIN PUBLIC KEY-----
MIICIjANBgkqhkiG9w0BAQEFAAOCAg8AMIICCgKCAgEAyKoOYzp1rhwXISRi61BY
XBEr2PalSK8lEVOL2USy7mpy0OubOlFyujawyQcBcCn+uPOJ/WaK+POhNWcLLoiK
L2m8GViaQm7SMwdLKUXFgKSPHcG/1m6Vu+TNBKTfQqT60PjEYIrn5NW9ZrM0cUhK
REmsbeAMBevdSaW9UwY9iIhprrgovvT8SzKhF8ZOIZKXfJX4VNk0y/7VJYNuGGqH
3npxV7OKd4yTGRGqFcC9kJ84me3thiu0yqlOjASmfWIwIwcfp4j6BEM2LuqKd7yX
h51/O+MTthkuxV36moDKfdgdOFsvlCFkziaYLScCX9lOlmZHtOfJTAOXxTmM7qGr
wTGK0vhvTi8k9dBmH/dccredQBtPOfM/FEdeyakGLoTcDguiBS/4El3I2KtF6B2h
OGoBumR915/cI4drr5yPMduZ7gjs7ZEZnVkeVzic24TfUHpnOYzrhucNJtHMBDj9
6d1Gk82AhtuF9KlusLmCb6qXCWQSp/A4RZpN37E/p9q8rLp/7B/zp8X2TVvecPNy
BdMagdktdEqK7WPlYMcUp56JaOph8vqYoU+oGyCpWoLvcXFb75o4eefuu6Rs5SyM
c9JCCJ0DDFPjCRFnGPkvsKxFCzMFqH1jpWH0RQIrgmNVM5PO84iRH9YJsSPQzpMj
KvK/ZH4YgR9wNkBNagFo7lsCAwEAAQ==
-----END PUBLIC KEY-----
```

### 1.3 Payload schema

Top level:

```
metadata: {homebrew_version, bottle_tag, generated_at}
formulae: {name: FormulaEntry}            # 8598 entries
casks: {token: CaskEntry}                 # 7723 entries
formula_aliases: {alias: name}
formula_renames: {old: new}
cask_renames: {old: new}
formula_tap_git_head: "<sha>"
cask_tap_git_head: "<sha>"
formula_tap_migrations: {name: "user/repo"}
cask_tap_migrations: {token: "user/repo"}
```

Ruby symbols are serialized as strings with a leading colon (`":build"`,
`":any"`, `":sequoia"`). Keys of hashes that were symbols are `":date"` etc.
Optional keys are omitted, never null. Placeholders `$HOMEBREW_PREFIX`,
`$HOMEBREW_CELLAR` and `$HOME` (written `/$HOME` in some fields) appear in
caveats and service values; casks use `$APPDIR` and `$HOMEBREW_PREFIX`.

FormulaEntry (key: count of formulae carrying it):

```
desc 8598, homepage 8598, license 8598 (string, or object like {":any_of": [...]}; render like brew's SPDX formatter),
ruby_source_checksum 8598 (sha256 string), stable_version 8598,
stable_url_args 8598: [url] or [url, {":tag": .., ":revision": .., ":using": ..}],
stable_checksum 8336, head_url_args 4485,
bottle_checksum 8432 (sha256 of the bottle blob for THIS bottle_tag; absent = no bottle),
bottle_manifest_checksum (every entry with a bottle_checksum, since Homebrew 7; sha256 of the bottle's own OCI manifest, see section 2),
bottle_cellar 3804: ":any" (2788) or "/opt/homebrew/Cellar" (1016). ABSENT MEANS ":any_skip_relocation" (4794).
bottle_tag 1137: ":all" or an older tag like ":arm64_sequoia" when the bottle for this platform is served under another tag.
bottle_rebuild 1669 (integer > 0), revision 1190 (integer > 0), version_scheme 126,
stable_dependencies 7337: [ "name" | {"name": ":build"} | {"name": ":test"} | {"name": [":build", ":test"]} | {"name": ":optional"|":recommended"} | requirement ],
  # requirement: a symbol in place of the name. ":linux" | ":macos" | ":xcode" | {":macos": [":ventura"]} | {":maximum_macos": [":sequoia", ":build"]} | {":arch": [":arm64"]} | {":xcode": ["15.0", ":build"]} (version first, then tags). Never a formula name: Homebrew refuses to install when a runtime one is not satisfied.
head_dependencies 7402 (same shape),
stable_uses_from_macos 1811: [ ["name"] | ["name", {":since": ":sequoia"}] | [{"name": ":build"}] | [{"name": ":build"}, {":since": ..}] ],
head_uses_from_macos 1819,
executables 7216: ["bin names"],
stable_patches 820, caveats 530 (string with $HOMEBREW_PREFIX placeholders),
conflicts 509: [ ["name", {":because": "reason"}] ],
deprecate_args 495: {":date": "YYYY-MM-DD", ":because": ":deprecated_upstream"|"text", ":replacement_formula"?: .., ":replacement_cask"?: ..},
disable_args 489 (same shape),
service_args 360: [ [":run_type", ":immediate"|":interval"|":cron"], [":working_dir", ".."], [":log_path", ".."], [":error_log_path", ".."], [":keep_alive", true|{":always": true}|{":successful_exit": bool}|{":crashed": bool}|{":path": ".."}], [":interval", n], [":cron", "..."], [":environment_variables", {..}], [":process_type", ":background"|..], [":require_root", bool], [":launch_only_once", bool], [":restart_delay", n], [":root_dir", ..], [":input_path", ..], [":macos_legacy_timers", bool], [":sockets", ..] ],
service_run_args 357: a one-element list holding the `run` argument, so [ ["cmd", "arg", ...] ] or [ "cmd" ],
service_run_kwargs 3: {":macos": ["cmd", ...], ":linux": ["cmd", ...]} (present instead of service_run_args when `run` took keyword arguments),
service_name_args 3: a bare hash {":macos": "custom.label", ":linux": "unit"}, not a list,
keg_only_args 251: [":provided_by_macos"|":shadowed_by_macos"|":versioned_formula"|"free text reason", "optional explanation"],
aliases 249, versioned_formulae 218, oldnames 173,
post_install_steps 162 (see DESIGN.md section 7 and Library/Homebrew/install_steps.rb),
no_autobump_args 150, link_overwrite_paths 43 (globs relative to prefix),
pour_bottle_args 25: {":only_if": ":default_prefix"|":clt_installed"}
```

CaskEntry:

```
homepage, names: ["Display Name"], ruby_source_checksum: {":sha256": ".."}, ruby_source_path: "Casks/g/ghostty.rb",
tap_string: "homebrew/cask", version: "1.3.1" or "latest",
url_args: [url] or [url, {..}], url_kwargs 620: {":user_agent": "..."|":fake", ":referer": .., ":cookies": {..}, ":header": [..], ":using": ":post"|.., ":data": {..}, ":branch": .., ":only_path": ..},
sha256: "<hex>" or ":no_check",
raw_artifacts: [ [":app", ["Name.app"]] | [":app", ["Name.app", {":target": "Other.app"}]] | [":binary", ["path", {":target": "name"}]] | [":manpage", ["path"]] | [":bash_completion"|":zsh_completion"|":fish_completion", ["path"]] | [":font", ["file.ttf"]] | [":pkg", ["file.pkg", {":choices": [..], ":allow_untrusted": bool}]] | [":installer", {":script": {":executable": .., ":args": [..], ":sudo": bool}} | {":manual": "text"}] | [":suite", ["Dir"]] | [":artifact", ["src", {":target": "/abs/path"}]] | [":uninstall", {":quit": .., ":launchctl": .., ":signal": [[sig, id]], ":login_item": .., ":kext": .., ":script": {..}, ":pkgutil": .., ":delete": .., ":trash": .., ":rmdir": ..}] | [":zap", {same keys}] | [":preflight_steps"|":postflight_steps"|":uninstall_preflight_steps"|":uninstall_postflight_steps", {":steps": [..]}] | [":command_wrapper", ["name", {":executable": ".."}]] | [":generate_completions_from_executable", ["exe", "sub", {":shells": [..]}]] | [":qlplugin"|":prefpane"|":screen_saver"|":service"|":input_method"|":dictionary"|":colorpicker"|":mdimporter"|":vst_plugin"|":vst3_plugin"|":audio_unit_plugin"|":keyboard_layout", ["path"]] ],
desc 5079, depends_on_args 5012: {":macos": ":ventura" | {">=": [":ventura"]} | [":sonoma", ":sequoia"] , ":arch": ":arm64"|[..], ":cask": [..], ":formula": [..], ":maximum_macos": ..},
auto_updates 1953, disable_args 897, deprecate_args 294, caveats_rosetta 780, raw_caveats 212,
conflicts_with_args 344: {":cask": [..], ":formula": [..]},
container_args 40: {":nested": "inner.dmg"} | {":type": ":naked"|":dmg"|..},
renames 29, languages 28, language_variations 28
```

Artifact paths starting with `$APPDIR` refer to the resolved app directory.
A bare relative path is relative to the staged directory.

### 1.4 Bottle tag

`<arch>_<os_name>` with arch `arm64` (x86_64 macOS omits the arch prefix:
`sonoma`, not `x86_64_sonoma`). macOS names: 27 golden_gate, 26 tahoe, 15
sequoia, 14 sonoma, 13 ventura, 12 monterey, 11 big_sur. Linux: `arm64_linux`,
`x86_64_linux`. `:all` bottles are architecture independent. macOS version
comes from `/System/Library/CoreServices/SystemVersion.plist`
`ProductVersion` (or `sw_vers -productVersion`).

## 2. Bottle registry (ghcr.io)

- Root: `https://ghcr.io/v2/homebrew/core` (`HOMEBREW_BOTTLE_DOMAIN`). Third-party taps use `https://ghcr.io/v2/<user>/<repo-without-homebrew->`.
- Image name: formula name with `@` replaced by `/` and `+` by `x` (`python@3.14` -> `python/3.14`).
- Manifest tag: `<version>` for rebuild 0, `<version>-<rebuild>` otherwise, where version is `pkg_version` (`<stable_version>` or `<stable_version>_<revision>`). Example: `hello/manifests/2.12.3-1`, `jq/manifests/1.8.2-1`.
- Manifest digest (Homebrew 7, `Bottle#github_packages_manifest_resource`). The metadata pins the manifest, because a tag can be moved to another one and the manifest carries the relocation metadata:
  - The API's `bottle_manifest_checksum` names the bottle's own manifest: `GET .../manifests/sha256:<digest>` with `Accept: application/vnd.oci.image.manifest.v1+json`. The response has `layers` and top-level `annotations`, the same ones the index entry has plus `sh.brew.attestation`.
  - `manifest_sha256 "<digest>"` in a tap formula's `bottle do` block names the index: same URL form with the index `Accept` header.
  - With neither, the index is fetched by tag, as Homebrew 6 always did.
  - The digest is checked every time the manifest is read, cached copies included. A mismatch is `SHA-256 mismatch`; an invalid manifest is fetched once more before the error is reported and is not left in the cache.
- Request by tag: `GET /v2/homebrew/core/<image>/manifests/<tag>` with headers `Authorization: Bearer QQ==` and `Accept: application/vnd.oci.image.index.v1+json`. Response is an OCI image index. Select the entry whose `annotations["org.opencontainers.image.ref.name"]` equals `<version>.<bottle_tag>` (rebuild 0) or `<version>.<bottle_tag>.<rebuild>`; for `:all` bottles the tag part is `all`. When the API says `bottle_tag` is another tag, select that tag.
- Per-platform annotations: `sh.brew.bottle.digest` (sha256 of the blob; must be there and equal the API `bottle_checksum`), `sh.brew.bottle.size`, `sh.brew.bottle.installed_size`, `sh.brew.license`, `sh.brew.path_exec_files`, `sh.brew.sbom.supplement`, `sh.brew.tab` (JSON string; keys `homebrew_version`, `changed_files`, `linkage_files` (optional), `binary_relocation_files` (optional), `padded_prefix` (optional bool), `built_prefix` (optional), `source_modified_time`, `compiler`, `runtime_dependencies`, `arch`, `built_on`).
- Blob: `GET /v2/homebrew/core/<image>/blobs/sha256:<digest>` with the same Authorization header; follows a redirect to a CDN. Body is a gzip tarball whose entries start with `<name>/<version>/`.
- A `HOMEBREW_BOTTLE_DOMAIN` mirror (`Bottle#fetch`, `Bottle#manifest_resource`):
  - Unless it is `https://ghcr.io/v2/<org>/<repo>` itself, it is a plain web
    server: the bottle is `<domain>/<name>-<pkg_version>.<bottle_tag>.bottle[.<rebuild>].tar.gz`,
    URL-encoded (`openssl%403-...`), with no `Authorization` header.
  - The manifest is asked from the mirror first and from
    `https://ghcr.io/v2/homebrew/core` when the mirror has none, since many
    mirrors hold only the bottles.
  - A bottle the mirror does not have comes from ghcr.io, after `Warning:
    Bottle missing, falling back to the default domain...`. A checksum
    mismatch is an error, not a missing bottle.
  - fastbrew does not support a plain web server as a third-party tap's own
    `root_url`: Homebrew takes such a bottle's tab from the receipt inside it.
- `HOMEBREW_GITHUB_PACKAGES_TOKEN`/`_USER` may replace the anonymous token; `HOMEBREW_ARTIFACT_DOMAIN` rewrites the ghcr host.
- The `Authorization` header goes only to GitHub Packages itself and to the
  manifests of a `HOMEBREW_BOTTLE_DOMAIN` the user configured. Homebrew attaches it from
  `CurlGitHubPackagesDownloadStrategy`, which `DownloadStrategyDetector`
  selects for `https://ghcr.io/v2/...` alone, so a third-party tap's own
  `bottle do root_url` downloads through the plain curl strategy with no
  credentials; fastbrew scopes the header the same way, by the URL before
  any `HOMEBREW_ARTIFACT_DOMAIN` rewrite. With an artifact domain set the
  header is sent only when a token is configured, never the anonymous
  `Bearer QQ==` (`curl_github_packages_download_strategy.rb`).

Cache naming (shared with Homebrew):

- Blob: `$CACHE/downloads/<sha256 hex of the blob URL>--<name>--<pkg_version>.<bottle_tag>.bottle[.<rebuild>].tar.gz` and a symlink `$CACHE/<name>--<pkg_version>.<bottle_tag>.bottle[.<rebuild>].tar.gz` pointing to it (Homebrew's symlink is `<name>--<pkg_version>` without extension as seen on disk: `jq--1.8.2 -> downloads/<hash>--jq--1.8.2.arm64_tahoe.bottle.1.tar.gz`). Use the on-disk form: symlink name `<name>--<pkg_version>`.
- Manifest: `$CACHE/downloads/<sha256 hex of the manifest URL, by digest when there is one>--<name>-<version[-rebuild]>.bottle_manifest.json` with symlink `$CACHE/<name>_bottle_manifest--<version[-rebuild]>`.
- From a plain-file mirror: `$CACHE/downloads/<sha256 hex of the URL>--<name>-<pkg_version>.<bottle_tag>.bottle[.<rebuild>].tar.gz` (one dash) with symlink `$CACHE/<name>--<pkg_version>.<bottle_tag>.bottle[.<rebuild>].tar.gz`.
- Partial downloads use a `.incomplete` suffix.

## 3. Keg layout and receipt

- Keg: `$CELLAR/<name>/<pkg_version>/`. Contains the payload plus `INSTALL_RECEIPT.json`, `.brew/<name>.rb` (formula source snapshot, present in bottles), often `sbom.spdx.json`.
- `$PREFIX/opt/<name>` -> relative symlink `../Cellar/<name>/<version>` (also for each alias and each oldname).
- `$PREFIX/var/homebrew/linked/<name>` -> relative symlink `../../../Cellar/<name>/<version>`, present only when linked (not for keg-only).
- `$PREFIX/var/homebrew/pinned/<name>` -> relative symlink to the pinned keg. `<name>` is the rack the keg is in, so a renamed formula may be pinned under its old name: Homebrew looks at the records of all `Formula#possible_names` (the name, the old names, the aliases). `pin` leaves an existing record alone, and pins the keg with the highest version scheme and version. `pinned_casks/<token>` likewise for casks.
- Locks: `$PREFIX/var/homebrew/locks/<name>.formula.lock` (`flock(LOCK_EX|LOCK_NB)`), and `<token>.cask.lock` for casks. The locked path named in the error is the rack (`$CELLAR/<name>`) or `$PREFIX/Caskroom/<token>`, not the lock file. On contention Homebrew raises `OperationInProgressError` (`exceptions.rb`), printed as:

  ```text
  Error: A `brew` process has already locked <locked path>.
  Please wait for it to finish or terminate it to continue.
  ```

  DIFFERENCE: Homebrew takes this lock for `install`, `reinstall`, `upgrade`
  and a plain `uninstall` (`Keg#lock`), but not for `uninstall --force` nor for
  `cleanup`, so either can delete a keg another `brew` is installing into.
  fastbrew takes it for every destructive operation on a rack: uninstall
  (forced or not), autoremove, `link`/`unlink`, and cleanup's keg removal.
  `uninstall` and `link` fail with the message above; `cleanup` prints it as a
  `Warning:` and skips that rack, the way `Cleanup#cleanup_keg` skips a keg it
  cannot remove, then carries on with the rest of the run. A `--dry-run` of any
  of them writes nothing and takes no lock. The install path releases its locks
  before its final cleanup step, which takes them again.

  `cleanup` also removes the extraction staging directories
  `$CELLAR/<name>/.fastbrew-<uuid>` that a killed install leaves behind, and
  the rack with them when nothing else is in it. Homebrew unpacks elsewhere
  and has no equivalent. The sweep holds the rack's formula lock, so a
  running install keeps its own staging directory.

- Download locks (Homebrew 7): `$PREFIX/var/homebrew/locks/<file name>.download.lock`
  is held while `<file name>` is written, where the file is the `.incomplete`
  one of a cached download or the target of an API file. A second process
  waits for it, up to three minutes. `cleanup` skips an `.incomplete` file
  whose lock is held.

- Reinstall backup: a pour that replaces a keg moves it to
  `$CELLAR/<name>/<pkg_version>.reinstall` and keeps it until the install has
  finished, then removes it; a failure anywhere in between puts it back,
  together with its `opt` and `linked` records
  (`Homebrew::Reinstall.backup`/`restore_backup`). `cleanup` sweeps a backup a
  killed run left behind, as `Cleanup#cleanup_reinstall_kegs` does.
  DIFFERENCE: Homebrew's `Formula#installed_kegs` reports such a leftover as an
  installed version (`rack.subdirs`); fastbrew does not, so a stale backup can
  never make a rack look like it holds two versions.

DIFFERENCE: Homebrew's `FormulaInstaller#pour` writes the tab before `finish`
links the keg and seeds `etc`/`var`, so a keg whose finishing raised keeps a
receipt and the next `brew install` calls it installed without ever completing
the work. fastbrew writes the receipt as the last step of finishing: until then
the keg carries none, it is removed along with its links, and a retry does the
whole install. A link that failed is not such a failure — Homebrew reports it
and carries on — so the receipt is written and the keg stays installed.

`INSTALL_RECEIPT.json` written after pouring a bottle (pretty JSON, 2-space
indent, key order as below; keys `built_prefix`, `padded_prefix`,
`linkage_files`, `binary_relocation_files`, `relocated_build_prefix`,
`relocated_files`, `stdlib` are omitted when null):

```json
{
  "homebrew_version": "7.0.24",
  "used_options": [],
  "unused_options": [],
  "built_as_bottle": true,
  "poured_from_bottle": true,
  "loaded_from_api": true,
  "loaded_from_internal_api": true,
  "installed_on_request": true,
  "changed_files": ["lib/pkgconfig/libjq.pc"],
  "time": 1778031361,
  "source_modified_time": 1773700688,
  "compiler": "clang",
  "aliases": [],
  "runtime_dependencies": [
    {"full_name": "oniguruma", "version": "6.9.10", "revision": 0, "bottle_rebuild": 0, "pkg_version": "6.9.10", "declared_directly": true, "compatibility_version": 1}
  ],
  "source": {
    "spec": "stable",
    "versions": {"stable": "1.8.2", "head": null, "version_scheme": 0, "compatibility_version": null},
    "path": "/Users/me/Library/Caches/Homebrew/api/internal/packages.arm64_tahoe.jws.json",
    "tap_git_head": null,
    "tap": "homebrew/core"
  },
  "arch": "arm64",
  "built_on": {"os": "Macintosh", "os_version": "macOS 26", "cpu_family": "dunno", "xcode": "26.3", "clt": "26.3.0.0.1.1771626560", "preferred_perl": "5.34"}
}
```

Rules: `changed_files`, `linkage_files`, `binary_relocation_files`,
`source_modified_time`, `compiler`, `stdlib`, `built_on`, `built_prefix`,
`padded_prefix` come from the manifest tab, falling back to the receipt the
bottle itself ships when the annotation is absent or was built for another OS
(`Utils::Bottles.load_tab`). `installed_as_dependency` is *not* written:
Homebrew 6's `Tab#to_json` dropped it (`tab.rb` calls it "the long-removed
`installed_as_dependency`") and receipts written by 6.0.x have no such key.
Receipts from Homebrew 4 and 5 still carry it, so it is read and preserved
when an old receipt is rewritten. `runtime_dependencies` lists the full
transitive runtime closure in dependency order, `declared_directly` true for
direct deps, each with the installed pkg_version. Homebrew 7 adds each
dependency's `compatibility_version` from its formula, omitted when the formula
sets none; `source.versions.compatibility_version` stays null for a poured
keg. `homebrew_version`: use the
Homebrew version fastbrew emulates (constant, currently `7.0.24`); do not
append text, Homebrew parses it as a `Version`. `time` is install time in
seconds. `source.path` is the API file path. `installed_on_request` is false
for dependencies.

The receipt is written with `Pathname#atomic_write`, which keeps an existing
file's mode and gives a new one `0666 & ~umask` (0644 normally), not the 0600
a temporary file would default to.

`N files, SIZE` (`Pathname#abv`, printed by `info`, the install summary line
and `Uninstalling ...`) comes from `DiskUsageExtension#compute_disk_usage`:
every non-directory entry counts as a file except `.DS_Store`, the byte total
adds the `lstat` size of directories and symlinks as well as files, and a
hardlinked inode is counted once. The count is omitted when it is 1.

## 4. Relocation

Placeholders inside bottles: `@@HOMEBREW_PREFIX@@`, `@@HOMEBREW_CELLAR@@`,
`@@HOMEBREW_REPOSITORY@@`, `@@HOMEBREW_LIBRARY@@`, `@@HOMEBREW_PERL@@` and
`@@HOMEBREW_JAVA@@`. The last two expand differently on macOS
(`extend/os/mac/keg_relocate.rb#prepare_relocation_to_locations`) than in the
generic code, and macOS wins:

- `@@HOMEBREW_PERL@@` -> `$PREFIX/opt/perl/bin/perl` when the formula is `perl`
  or lists `perl` as a directly declared runtime dependency; otherwise
  `/usr/bin/perl<tab.built_on.preferred_perl>` when that file exists, else
  `/usr/bin/perl<MacOS.preferred_perl_version>` (`5.34` on Sonoma and newer,
  `5.30` before). Only the generic (Linux) code uses
  `$PREFIX/opt/perl/bin/perl` unconditionally.
- `@@HOMEBREW_JAVA@@` -> `$PREFIX/opt/<openjdk dep name>/libexec/openjdk.jdk/Contents/Home`
  on macOS (the generic code stops at `libexec`), and only when a runtime
  dependency matches `openjdk(@n)?`.

Only `@@HOMEBREW_PREFIX@@` and `@@HOMEBREW_CELLAR@@` are ever expanded in
Mach-O install names, and only at the start of a name (`relocated_name_for`);
all six are expanded in text files.

Per cellar kind (from the API `bottle_cellar`):

1. `:any_skip_relocation` (key absent): only `skip_linkage` is set, so the Mach-O step is skipped — the text step still runs. `formula_installer.rb#pour` always calls `replace_placeholders_with_locations(tab.changed_files, skip_linkage:, ...)`, and `replace_text_in_files` runs whatever `skip_linkage` is. Skip-relocation bottles routinely need it: `ack` 3.10.0 is `:any_skip_relocation` with `changed_files: ["bin/ack"]` and a `#!@@HOMEBREW_PERL@@` shebang that must be expanded. The symlink relativization below also still runs.
2. `:any`: text replacement of placeholders in the files listed in the tab's `changed_files` (all files when the key is *missing* — an empty list means nothing to do, so the two must be told apart: scan text files, which `Keg#text_files` decides with `file`, plus `.la`/`.lai` libtool files, excluding `.brew/<name>.rb` and `Metafiles::EXTENSIONS` but always including a shebang file and `orig-prefix.txt`). Hardlinked files are rewritten once and re-linked. Then Mach-O relocation of `linkage_files` (all Mach-O files when the key is missing): replace placeholders in `LC_ID_DYLIB`, `LC_LOAD_DYLIB`/`LC_LOAD_WEAK_DYLIB`/`LC_REEXPORT_DYLIB`/`LC_LOAD_UPWARD_DYLIB` names and `LC_RPATH` paths; handle fat binaries; keep load command sizes 8-byte aligned; if the new string does not fit in the existing command and the header pad is exhausted, fall back to `install_name_tool`. The header pad ends at the first section's file offset (`MachOFile#low_fileoff`); an edit never changes the file's size, it rebuilds the load-command region in place and NUL-pads the slack. Note that modern `install_name_tool` (Xcode 26) also refuses to grow load commands past the pad ("larger updated load commands do not fit"), so that fallback only helps with layouts the in-place editor rejects; a bottle whose pad is genuinely exhausted cannot be relocated, and Homebrew fails the pour there too (ruby-macho raises `HeaderPadError` out of `change_install_name`). Re-sign every modified file: `codesign --sign - --force --preserve-metadata=entitlements,requirements,flags,runtime <file>` (parallel across files).
3. Fixed cellar (`/opt/homebrew/Cellar`): steps of 2, then if `$PREFIX` differs from the bottle's built prefix (`built_prefix` when `padded_prefix` is true, otherwise the cellar's parent), rewrite raw prefix strings inside binaries listed in `binary_relocation_files` (NUL-terminated C strings only, valid UTF-8, no control chars, at most 16384 bytes, new prefix padded with NULs or extra `/` to keep the byte length; refuse when the new prefix is longer than the old one) and re-sign. Padded prefix constant on macOS arm64: `"/opt/homebrew/.brew-padded-arm64"` left-justified with `_` to 64 bytes. Record `relocated_build_prefix` and `relocated_files` in the receipt. Otherwise Homebrew refuses to pour: `<name> was built for /opt/homebrew and can only be relocated to a prefix with a maximum length of 13 characters`. DIFFERENCE: Homebrew 6.1 says this as a warning over three lines (``Building <name> from source as the bottle needs:`` plus the `HOMEBREW_CELLAR`/`HOMEBREW_PREFIX` it wants and ``Your prefix `<p>` is N characters long, but this bottle can only be relocated to a prefix with a maximum length of M characters.``) and then builds from source. fastbrew cannot build, so it states the same facts on one line — `<name> was built for /opt/homebrew and can only be relocated to a prefix with a maximum length of M characters (yours is <prefix>, N characters)` — and delegates to `brew`, or fails with that text under `FASTBREW_NO_DELEGATE`.

Afterwards, absolute symlinks whose target starts with the build prefix or
its cellar are rewritten to relative links against our prefix, for every
cellar kind, whenever the build prefix differs from ours. The build cellar is
`<built_prefix>/Cellar` when the tab has a built prefix and the tag's
`default_cellar` otherwise; the built prefix is derived from trusted data (the
tag's padded-prefix constant when `padded_prefix` is true, else the cellar's
parent), never from the unauthenticated `built_prefix` annotation.

Homebrew runs the Mach-O step before the text step; the two file sets are
disjoint in practice (a Mach-O file is never in `changed_files`), so the order
does not matter.

## 5. Linking

`link` after `optlink`:

- `etc`: create directories (`mkpath`), link files.
- `bin`, `sbin`: link files directly inside; do not descend into subdirectories.
- `include`: link (subtree symlink) except `postgresql@N` -> mkpath.
- `share`: `info/*.info(.gz)` and `info/dir` are info files (link, then run `install-info`); skip `locale/locale.alias` and `icons/**/icon-theme.cache`; mkpath for anything matching `(locale|man)/<lang>[_TT][.codeset][@modifier]`, `icons/**`, `zsh*`, `fish*`, `pwsh*`, `lua/**`, `guile/**`, `postgresql@N*`, `pypy*` and for the exact paths in `Keg::SHARE_PATHS`: `aclocal`, `cps`, `doc`, `info`, `java`, `locale`, `man`, `man/man[1-8]`, `man/cat[1-8]`, `applications`, `gnome`, `gnome/help`, `icons`, `mime`, `mime/packages`, `mime-info`, `pixmaps`, `postgresql`, `sounds`; everything else: link. The prefix rules are unanchored regexes, so everything below a match is mkpath too (`share/locale/de/LC_MESSAGES` and `lib/python3.N/site-packages` are real directories in a real prefix). `javadoc`, `cmake`, `emacs`, `pkgconfig`, `bash-completion`, `elisp`, `metainfo` and `nvim` are *not* in `SHARE_PATHS` and are linked as directories.
- `lib`: skip `charset.alias`; mkpath for `cps`, `pkgconfig`, `cmake`, `dtrace`, `gdk-pixbuf*`, `ghc`, `gio*`, `lua*`, `mecab*`, `node*`, `ocaml*`, `perl5*`, `php`, `postgresql@N`, `pypy*`, `python[23].N*`, `R*`, `ruby*`; else link.
- `Frameworks`: `X.framework` and `X.framework/Versions` -> mkpath, else link.
- Skip `.DS_Store`, `.pyc/.pyo` inside `site-packages`, sources whose resolved path already is the destination, and sources resolving into another keg's `opt` path. Prune `.app` directories (never link them).
- A destination that is a symlink into another keg's directory is resolved by converting it to a real directory and linking that keg's files into it (`resolve_any_conflicts`).
- Conflict (destination exists and is not ours): abort with `Keg::ConflictError`, whose parts are joined with `\n` so the "Target" line is followed by the suggestion on its own line:

  ```text
  Error: Could not symlink <src relative to the keg>
  Target <dst>
  already exists. To remove it, run:
    rm '<dst>'

  To list all files that would be deleted, run:
    brew link --overwrite <name> --dry-run

  To force the link and overwrite all conflicting files, run:
    brew link --overwrite <name>
  ```

  When `<dst>` resolves into another keg the middle paragraph is `is a symlink belonging to <other>. You can unlink it:` / `  brew unlink <other>` instead. `--overwrite` deletes the destination first; a destination covered by `link_overwrite_paths` is moved to `$CACHE/Backup/<path relative to the prefix>` and restored if the link fails. Roll back links created so far on failure.
- A conflicting symlink that an installed cask owns is replaced instead (Homebrew 7), with a trailing `Overwrote symlinks from the <token> cask:` warning that names `brew unlink --formula <name> && brew link --cask <token>`; a failed link puts it back.
- Removing a keg while another version stays installed keeps `opt/<alias>` and `opt/<name>@N` records that still resolve; only dangling ones go (`Keg#uninstall`, `Keg#remove_old_aliases`). `cleanup` never unlinks.
- Which kegs `cleanup` removes (`Formula#eligible_kegs_for_cleanup`), over the racks of every name the formula may have, compared by version scheme and then version:
  - The latest version is installed: every keg older than it. For a formula loaded for its HEAD spec that is every keg but the newest HEAD one, and all HEAD kegs of the same age stay with it.
  - It is not installed, but the rack holds more than one version (Homebrew 7): every keg older than the newest one with a receipt. A keg without a receipt never goes.
  - A linked keg, a pinned one, and one whose `.keepme` file names an existing path always stay. `cleanup <formula>` says so: `Warning: Skipping (old) <keg> due to it being linked` (or `pinned`), `Warning: Skipping <keg> as it is needed by <path>`, and `Warning: Skipping <name>: most recent version <version> not installed` when nothing can be judged.
  - DIFFERENCE: a keg whose receipt cannot be parsed keeps its whole formula, with a warning.
- Which downloads `cleanup` removes (`cleanup/stale_packages.rb`): everything older than `HOMEBREW_CLEANUP_MAX_AGE_DAYS` or `--prune`; a bottle of a version that is neither current nor kept in the Cellar, or for another system or rebuild; a bottle manifest when its bottle goes, and not before; a cask download of another version than the current one. `-s` adds the downloads of the current version of what is not installed, `$CACHE/api-source`, and the API files of other systems. The language package manager caches (`cargo_cache`, `pip_cache`, ...) go whole, except that `npm_cache` and `pnpm_cache` lose only files past the age limit. A file in `downloads` goes with its last symlink. `cleanup` leaves the Caskroom alone; only its broken symlinks go.
- After an install, upgrade or reinstall the same rules run for the named packages, under one `==> Cleanup` heading that is printed only when something goes, and for everything when `$CACHE/.cleaned` is more than `HOMEBREW_CLEANUP_PERIODIC_FULL_DAYS` (30) days old. `HOMEBREW_NO_INSTALL_CLEANUP` turns both off; `HOMEBREW_NO_CLEANUP_FORMULAE` protects formulae and what they depend on.
- DIFFERENCE: fastbrew does not clean what only the Ruby `brew` creates: portable Ruby, `bootsnap`, and entries of the `linkage` database.
- `unlink` removes every symlink in the prefix that resolves into the keg and prunes empty directories, then removes the linked record. Info files are unregistered with `install-info --delete`.

Keg-only text (Homebrew 7): `<name> is keg-only because <reason>.` / `It is not symlinked into <prefix> by default.`, then `To put <name> first in your PATH, run:`, `If compilers cannot find <name>, set:` and ``If `pkgconf` cannot find <name>, set:`` hints for whichever of `bin`, `sbin`, `lib`, `include`, `lib/pkgconfig` and `share/pkgconfig` the current version's keg has. The values are quoted for the user's `$SHELL` (`Utils::Shell`). A linked keg-only formula gets no such text.

## 6. Casks

Caskroom: `$PREFIX/Caskroom/<token>/<version>/` (staged files, with symlinks to moved artifacts), `$PREFIX/Caskroom/<token>/.metadata/<version>/<timestamp>/Casks/<token>.json`, `.metadata/config.json`, `.metadata/INSTALL_RECEIPT.json`. Timestamp format `%Y%m%d%H%M%S.%L` in UTC (e.g. `20250909173901.961`). The installed cask JSON is `{"url_specs": {"only_path": ..}}` (empty object when unset) plus an `artifacts` list when the receipt cannot stand in for the whole cask: an empty one for a cask without uninstall or zap artifacts, and the full list (each with its resolved `target`) for an `auto_updates` app that also has artifacts the receipt leaves out (`Cask::Installer#save_caskfile`).

Cask receipt (`INSTALL_RECEIPT.json`):

```json
{"homebrew_version": "7.0.24", "loaded_from_api": true, "loaded_from_internal_api": true, "uninstall_flight_blocks": false, "installed_on_request": true, "time": 1757439542, "runtime_dependencies": {}, "source": {"tap": "homebrew/cask", "tap_git_head": "<sha>", "version": "1.1.3", "path": "<api file path>"}, "arch": "arm64", "uninstall_artifacts": [{"app": ["Ghostty.app"]}, {"binary": ["/Applications/Ghostty.app/Contents/MacOS/ghostty"]}, {"zap": [{"trash": [..]}]}], "built_on": {..}}
```

`Cask::Tab#to_json` writes exactly these keys, in this order. Receipts from
Homebrew 4.x carry `installed_as_dependency` and no `loaded_from_internal_api`;
read both shapes, write the current one. `uninstall_artifacts` lists the
artifacts that have an uninstall phase (plus `zap`) in v2 JSON form, with
`$APPDIR`/`$HOMEBREW_PREFIX`/`$HOME` resolved but `~` left alone, and blank
arguments dropped. `pkg`, `installer` and `generated_script` have no uninstall
phase and are not listed. Symbols are written as plain strings, and
`generate_completions_from_executable` always records `base_name`,
`shell_parameter_format` and the resolved `shells`.

For a cask from a tap, `loaded_from_api` is false, `source.path` is the `.rb`
file and `source.tap_git_head` the tap's HEAD. An `auto_updates` cask with one
app also gets `source.bundle_short_version` and `source.bundle_version`, the
versions in the app's `Info.plist`, unless the app was adopted.
`runtime_dependencies` lists the casks (`full_name`, `version`,
`declared_directly`) and formulae the cask needs, recursively. Difference from Homebrew: an artifact the install
skipped is not listed either, so a `--no-binaries` install records no `binary`
or `command_wrapper` entry. Homebrew records them regardless and its uninstall
then removes whatever symlink sits at the target; fastbrew records only what it
installed and unlinks only a symlink that points at this cask
(`Symlinked#target_links_to_source?`).

`config.json`: `{"default": {"languages": [..], "appdir": "/Applications", "appimagedir": "~/Applications", "keyboard_layoutdir": "/Library/Keyboard Layouts", "colorpickerdir": "~/Library/ColorPickers", "prefpanedir": "~/Library/PreferencePanes", "qlplugindir": "~/Library/QuickLook", "mdimporterdir": "~/Library/Spotlight", "dictionarydir": "~/Library/Dictionaries", "fontdir": "~/Library/Fonts", "servicedir": "~/Library/Services", "input_methoddir": "~/Library/Input Methods", "internet_plugindir": "~/Library/Internet Plug-Ins", "audio_unit_plugindir": "~/Library/Audio/Plug-Ins/Components", "vst_plugindir": "~/Library/Audio/Plug-Ins/VST", "vst3_plugindir": "~/Library/Audio/Plug-Ins/VST3", "screen_saverdir": "~/Library/Screen Savers"}, "env": {..from HOMEBREW_CASK_OPTS..}, "explicit": {..from flags..}}` with `~` expanded. `binarydir` is `$PREFIX/bin`, `manpagedir` is `$PREFIX/share/man`, completions go to `$PREFIX/etc/bash_completion.d`, `$PREFIX/share/zsh/site-functions`, `$PREFIX/share/fish/vendor_completions.d`.

`languages` defaults to `defaults read -g AppleLanguages`. Keys come from
`Cask::Config::DEFAULT_DIRS` in that order; `env` and `explicit` hold only the
keys their layer set, parsed from `--appdir=`-style arguments (hyphens become
underscores, `--language=a,b` becomes the `languages` array).

Downloads are shared with Homebrew: the file is
`$CACHE/downloads/<sha256 of the url>--<basename>` (partial: `.incomplete`) and
the symlink is `$CACHE/Cask/<token>--<version><ext>` pointing at it. The
basename comes from `Content-Disposition` when the server sends one, else from
the resolved URL. A checksum mismatch deletes the file and aborts with
`SHA-256 mismatch` / `Expected:` / `  Actual:` / `    File:`.

DMG: `hdiutil attach -plist -nobrowse -readonly -mountrandom <tmpdir> <dmg>` with stdin `qn\n` (declines EULA prompts); on failure convert with `hdiutil convert -format UDTO -o <x.cdr>` and attach that. Parse the plist `system-entities[].mount-point`. Copy contents with `ditto`, excluding `UnpackStrategy::Dmg::Bom::DMG_METADATA` (`.background`, `.com.apple.timemachine.donotpresent`, `.com.apple.timemachine.supported`, `.DocumentRevisions-V100`, `.DS_Store`, `.fseventsd`, `.MobileBackups`, `.Spotlight-V100`, `.TemporaryItems`, `.Trashes`, `.VolumeIcon.icns`, `.HFS+ Private Directory Data\r`, `.HFS+ Private Data\r`) and aliases to system directories such as `/Applications`, then `chmod u+w` and `hdiutil detach -force`. An image `hdiutil` turns down as damaged fails with `macOS refused to mount the disk image:`. Homebrew switches to `diskutil image` on macOS 27.2 and falls back to `hdiutil`; fastbrew only uses `hdiutil`. ZIP: `ditto -x -k --sequesterRsrc <zip> <dir>` (or `unzip`). Fonts are moved (not copied) into `fontdir`. App move: if the target exists and `--force` is absent, abort with `It seems there is already an App at '<target>'.`; `--adopt` accepts an existing app with the same bundle versions, or the same contents. An upgrade or reinstall empties the old app and fills the same directory again, which keeps its Dock position and the permissions macOS granted it.

`rename "<from>", "<to>"` stanzas run on the staged files, after quarantining
and before any artifact. `<from>` may be a glob (first match), a missing one is
no error, and neither path may leave the staged directory or cross a symlink.

`command_wrapper` writes a read-only script to
`Caskroom/<token>/<version>/.homebrew-command-wrappers/<name>` and links it
into `$PREFIX/bin`.

Quarantine (`Library/Homebrew/cask/quarantine.rb` and
`extend/os/mac/cask/quarantine.rb`): after a download is fetched,
`Quarantine.cask!` registers it with LaunchServices by setting
`kCFURLQuarantinePropertiesKey` on it
(`kLSQuarantineTypeWebDownload`, agent name `Homebrew Cask`, the cask's `url`
as the data URL and its `homepage` as the origin URL). macOS then writes
`com.apple.quarantine` itself, as `<flags>;<hex time>;<agent>;<event uuid>`,
and records the event in its quarantine database; a download that already has
the attribute is left alone. Failing to write it is an error
(`CaskQuarantineError`). Difference from Homebrew, which always
quarantines: fastbrew keeps the older `--no-quarantine` switch (also read from
`HOMEBREW_CASK_OPTS`), which skips this step, and then nothing is propagated
either. `--quarantine` turns it back on.

The staged files then take the download's `com.apple.quarantine`
(`xattr -p`). When it is present, `Quarantine.propagate`
writes it onto every path under the staged directory (the directory itself
excluded, symlinks skipped, each made `u+w` first) after
`toggle_no_translocation_bit` ORs `0x0100` into the first `;`-separated field
and left-pads that field with zeroes to at least four hex digits
(`0083;...` becomes `0183;...`). Bit `0x0040` is the separate user-approval
flag. An upgrade sets it on the new app when the user had approved the old one
and the new one satisfies the old one's designated requirement, that is, the
same developer signed both; otherwise macOS asks again. A staged file that
cannot be given the attribute fails the install
(`CaskQuarantinePropagationError`).

`DeprecateDisable.message` is shared with formulae (`deprecate_disable/dsl.rb`):
`disabled` wins over `deprecated`, a `disable!` date in the future only
deprecates, and a `deprecate!` date in the future says nothing yet. The text is
`<status> because it <reason>.`, then `It was disabled on <date>.`, `It will be
disabled on <date>.` or, without a disable date, `The estimated disable date is
<deprecation date + 12 months>.` while that is not past, then
`Replacement:` and `  brew install --cask <token>` on lines of their own. The
reasons come from `CASK_DEPRECATE_DISABLE_REASONS`. `info --cask` prints it
after the homepage with its first letter upcased; `install` warns
`<token> has been <message>`, or fails with `Cask '<token>' has been <message>`
when the cask is disabled.

`info --cask` also prints an `==> Requirements` section whose single
`Required:` line lists `CaskDependent#requirements` in their order: the
architectures (`x86_64 architecture`, with `:intel`/`:arm` normalised to their
64-bit names), then `Linux`, `macos` and `maximum_macos`, the last two as
`MacOSRequirement#display_s` spells them (`macOS >= 13`, `macOS == 13 / 14`, or
a bare `macOS` when no version is given).

Before anything is fetched, `install` checks in this order: conflicts
(`conflicts_with cask:`), deprecation, then requirements. A cask that needs
Linux, has nothing to install on macOS, or needs `sudo` when
`HOMEBREW_NO_SUDO` is set is refused there. `--require-sha` refuses
`sha256 :no_check` even with `--force`.

The `requires_rosetta` caveat only shows on Apple Silicon without
`/Library/Apple/usr/libexec/oah/libRosettaRuntime`. The caveats of all casks in
a run come at its end, under one `==> Caveats` heading with a `==> <token>`
line each.

An `auto_updates` cask with exactly one app is outdated when the app itself is
older than the cask: `Cask#auto_updates_bundle_outdated?` compares the versions
in `Info.plist`, not the one in the Caskroom, so `--greedy` makes no
difference. `HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS` leaves these casks to a
greedy run. Any other `auto_updates` cask still needs `--greedy`,
`--greedy-auto-updates`, `HOMEBREW_UPGRADE_GREEDY` or its token in
`HOMEBREW_UPGRADE_GREEDY_CASKS`. When `upgrade` finds that the app has updated
itself past the recorded version, it moves the records along
(`Installer#refresh_self_update`): the staged directory, the metadata, the
receipt and the prefix symlinks, never the app. Disabled casks are neither
outdated nor upgraded. `upgrade --cask <token>` for a current cask prints
nothing; with `--dry-run` it says `Not upgrading <token>, <reason>`.

A `version :latest` cask carries no version to compare, so
`Cask#outdated_download_sha?` compares the container's sha256 with
`.metadata/LATEST_DOWNLOAD_SHA256`, written at install time. The container is
the only thing that can have changed, so `Cask#new_download_sha` downloads it
again rather than trusting the cache: fastbrew revalidates with a conditional
`GET` (`If-Modified-Since` from the cached file's mtime, like `curl
--time-cond`), keeps the cached file until a complete replacement has arrived,
and falls back to the cached copy when the server cannot be reached or answers
`304`. A missing record counts as outdated. This check only runs for a cask
named on the command line or under `--greedy`/`--greedy-latest`.

Pinning a cask (`brew pin --cask`, Homebrew 6) is a relative symlink
`$PREFIX/var/homebrew/pinned_casks/<token>` -> `Caskroom/<token>/<version>`
(`Cask#pin`). `pinned?` needs it to resolve, `pinned_version` is the basename
it points at, and `unpin` drops it even when it dangles. `Cask::Upgrade` never
upgrades a pinned cask: `upgrade` lists it under `==> 1 Pinned cask` as
`<full_name> <installed_version> -> <new version>`, after `Error: Not upgrading
N pinned package(s):` when casks were named. `outdated --verbose` appends `[pinned at <version>]`.
Pinning a cask with `auto_updates true` warns that it may update itself
anyway.

Uninstall directives run in `AbstractUninstall::ORDERED_DIRECTIVES` order:
`early_script`, `launchctl`, `quit`, `signal`, `login_item`, `kext`, `script`,
`pkgutil`, `delete`, `trash`, `rmdir`. `rmdir` waits until the other artifacts
are gone. `delete` and `trash` refuse relative paths, paths with `.` or `..`,
and everything on macOS's own list (`MacOS.undeletable?`). `quit` is skipped unless the
application is already running, otherwise AppleScript would launch it. macOS
Homebrew trashes through `NSFileManager#trashItemAtURL`; fastbrew moves the
path into `~/.Trash`, uniquifying the name. Difference from Homebrew: `delete`
removes what it can as the user and uses `sudo` only for what is left, where
Homebrew always uses `sudo`.

`uninstall` keeps the records until every artifact is out: the first failure
stops it, with `--force` too, so it can be tried again. Then the receipt, the
download checksum and `config.json` go, then the staged files; `--force`
removes the rest of `Caskroom/<token>` as well. The artifacts come from the
receipt, and an empty list there means that nothing was installed. A pinned
cask is skipped with an error unless `--force` is given. A cask another
installed cask depends on is refused without `--ignore-dependencies`. Several
failures are reported together under `Problems with multiple casks:`.

Replacing an installed version (`upgrade`, `reinstall`, and the automatic
upgrade `install` does for an outdated cask; `install --force` is no reinstall
and leaves a current cask alone) follows
`Cask::Upgrade.upgrade_cask`: fetch and verify the new container first, move the
predecessor's artifacts back into its staged directory, rename
`Caskroom/<token>/<version>` to `<version>.upgrading` and
`.metadata/<version>` to `<version>.upgrading` (`Installer#backup`), stage and
install the new version, then delete both backups
(`#purge_backed_up_versioned_files`). Any failure after the rename restores them
and reinstalls the predecessor's artifacts (`#restore_backup`,
`#revert_upgrade`), so a failed upgrade leaves the working version installed.
An upgrade reopens the apps its `quit` directives closed, unless `--no-quit` or
`HOMEBREW_NO_UPGRADE_QUIT_CASKS` kept them open. Differences from Homebrew: the
backup also covers `reinstall` and a predecessor that fails to uninstall, the
receipt and `config.json` are restored with it, and `reinstall` therefore
prints `Purging files` last. A
`.upgrading` directory is a version in flight, not an installed one, and is
skipped when discovering installed casks.

`--dry-run` never writes. `install --cask` prints
`==> Would install N cask(s):` followed by the full names of the casks that
are *not* installed on one space-separated line, then
`==> Would install N dependencies for <full name>:` per cask with an
uninstalled dependency (`Install.print_dry_run_casks` with
`include_installed: false`); an already-installed cask produces no output at
all, even when it is outdated. `upgrade --cask` prints
the plan of 9, which casks share with formulae. `brew reinstall` has no
`--dry-run` switch, so fastbrew's `reinstall --cask -n` wording is its own.
`uninstall --cask --dry-run`
prints `Would uninstall Cask <token>`, under `--zap` too.

In a sandbox run (`FASTBREW_REQUIRE_SANDBOX`) fastbrew never uses `sudo`,
AppleScript or `launchctl`.

## 7. Services

Plist path in the keg: `$CELLAR/<name>/<version>/sh.brew.<name>.plist` (label `sh.brew.<name>`; `service_name_args[":macos"]` overrides both). Homebrew also writes `sh.brew.<name>.service` (systemd) into the keg, and `sh.brew.<name>.timer` for `:cron`/`:interval` services. A formula whose `run` is for Linux only (`podman`) gets no files.

Label naming (`service/names.rb`): `sh.brew.<name>` is the default for the plist and, from Homebrew 7 on, for the systemd unit. `homebrew.mxcl.<name>` (plist) and `homebrew.<name>` (unit) are the legacy names of older kegs and of services started from them; both are still looked for, unless the formula names its service itself, which leaves only that name. Such a service shows up under its own label, `start` answers ``Service `x` is already loaded as `homebrew.mxcl.x`; a service label migration is pending. ...`` and `restart` moves it to the new label. fastbrew before 0.3 wrote the legacy names.

Generation rules (`Library/Homebrew/service.rb#to_plist`): `Label`, `ProgramArguments` (the resolved run command, placeholders replaced), `RunAtLoad` (`@run_at_load`, which is `true` unless the formula says `run_at_load false`; `run_type` does not change it, and the API never carries the flag, so bottled formulae always get `true`), then optionally `LaunchOnlyOnce`, `LegacyTimers`, `ExitTimeOut`, `TimeOut`, `ThrottleInterval`, `ProcessType` (capitalized), `Nice`, `StartInterval` (interval), `WorkingDirectory`, `RootDirectory`, `StandardInPath`, `StandardOutPath`, `StandardErrorPath`, `EnvironmentVariables` (with `PATH` prepended by `$PREFIX/bin:$PREFIX/sbin:/usr/bin:/bin:/usr/sbin:/sbin` when `environment_variables` includes `PATH: std_service_path_env`), `KeepAlive` (true, `{SuccessfulExit: b}`, `{Crashed: b}`, `{PathState: path}`), `Sockets`, `StartCalendarInterval` (cron fields that are not `*`), `LimitLoadToSessionType: [Aqua, Background, LoginWindow, StandardIO, System]`.

User overrides (`Service#effective_environment_variables`): the `KEY=value` lines of `$XDG_CONFIG_HOME/homebrew/services/<name>.env` (default `~/.homebrew/services/<name>.env`) replace or add to `EnvironmentVariables` whenever a service file is generated, at install time and by `start`/`run`/`restart`. A file that group or others may write is skipped with a warning, and so is any file for a root service.

XML format: the Ruby `plist` gem (`plist/generator.rb`) **sorts every dictionary by its key**, so the insertion order above only decides which keys appear, never where. One tab per nesting level, `<true/>`/`<false/>` for booleans, `<integer>`/`<string>`, `CGI.escapeHTML` for text, and the fixed three-line header ending in `<plist version="1.0">`. `FormulaInstaller#install_service` writes both files mode 0644 and creates `$PREFIX/var/log` when the plist text mentions it.

Runtime: user services live in `~/Library/LaunchAgents/<label>.plist` (domain `gui/<uid>`, or `user/<uid>` with a warning under `SUDO_USER`, or `SSH_TTY` when someone else owns `/dev/console`), root services in `/Library/LaunchDaemons` (domain `system`).

- `start` writes the freshly generated plist to the destination, removes one with the legacy label, creates the working and log directories, then runs `launchctl enable <domain>/<label>` and `launchctl bootstrap <domain> <plist>`.
- `run` bootstraps the keg's plist without enabling, or a temporary copy when the label or the environment differs from it. It refuses to run as root.
- `stop` runs `launchctl bootout <domain>/<label>` for every loaded label, and again each second while that exits 36 (`EINPROGRESS`) or the service is still there, for 60 seconds (`restart`: for ever), with `launchctl stop <label>` as the last resort. It then removes the plist. It works for a formula that is no longer installed.
- `restart` stops all named services before it starts any; one that was `run` is `run` again. DIFFERENCE: with both kinds named, Homebrew calls `run` for all of them, so a registered service comes back unregistered; fastbrew starts it.
- `kill` runs `launchctl stop <label>` and refuses for a `keep_alive` service.
- `cleanup` first kills loaded services without a plist in the destination directory, then removes `{homebrew,sh.brew}.*.{plist,service,timer}` files there whose service is not loaded, installed or not.

`start` and `restart` as root without `--sudo-service-user` hand the formula's files to root (`Cli.take_root_ownership?`); fastbrew delegates them to `brew`, as it does `--file`, `--keep`, `--no-wait` and `--max-wait`. The check that refuses to work under tmux, which reads the clipboard with `pbpaste`, is left out.

Status is read from `launchctl print <domain>/<label>` (`pid = N`, `last exit code = N`, `path = ...`) with `launchctl list <label>` (`"PID" = N;`, `"LastExitStatus" = N;`) as fallback.

launchd is not part of a sandbox: with `FASTBREW_REQUIRE_SANDBOX` set, `services` never runs the real `launchctl`, only the program `FASTBREW_LAUNCHCTL` names (the tests' stand-in). Without that no service is loaded and `start` fails.

`services list` prints `Name Status User File` with statuses `none`, `started`, `scheduled`, `stopped`, `error N`, `other`; `--json` emits `[{"name","status","user","file","exit_code"}]`. Column widths (`subcommand/list.rb#print_table`): name is `max(names, 4)`, user is `max(users, 4)`, status is `max(coloured status lengths, 15)` and the *header* uses `status width - 9` to allow for the nine bytes of colour escapes in each row. With colour disabled the rows are therefore nine spaces wider than the header; that is Homebrew's output and fastbrew reproduces it. The `File` column is empty unless the service is loaded, and `$HOME` in it is shortened to `~`.

With no service installed, `list` prints nothing at all and `list --json` prints `[]`; the hint ``No services available to control with `brew services` `` goes to stderr only when stderr is a terminal (`opoo ... if $stderr.tty?`), so a piped run is silent.

`services info <formula>` builds a `FormulaWrapper` around any formula, so a formula that ships no service prints `<name> (sh.brew.<name>)` with every flag `false` instead of failing, and `stop` and `kill` say that it is not started; `start`/`restart`/`run` reject it with ``Invalid usage: Formula `x` has not implemented #plist, #service or provided a locatable service file.`` Its `--json` object ends at `loaded_file`; a service adds `command` to `cron`, the latter as an object with `Month`, `Day`, `Weekday`, `Hour` and `Minute`. An unknown name fails in `Formulary.factory` first: `No available formula with the name "x".` Subcommand aliases: `ls`; `i`; `launch`/`load`/`s`/`l`; `unload`/`terminate`/`term`/`t`/`u`; `relaunch`/`reload`/`r`; `k`; `clean`/`cl`/`rm`. Without `--all`, a missing name is ``Invalid usage: Specify a formula name or use `--all`.``; with it, names are ignored with a warning and an empty list does nothing. `file` is the path through `opt/<name>`.

## 8. Version comparison

Port of `Library/Homebrew/version.rb`. Tokenize with the alternation (in
this order, case-insensitive): `alpha[0-9]*|a[0-9]+`, `beta[0-9]*|b[0-9]+`,
`pre[0-9]*`, `rc[0-9]*`, `p[0-9]*`, `.post[0-9]+`, `[0-9]+`, `[a-z]+`. Compare
token by token; a missing token is the null token; numeric 0 equals null;
numeric vs non-numeric: the numeric side wins if it is greater than null,
otherwise skip it; alpha < beta < pre < rc < patch/post; composite tokens
compare their numeric suffix; two string tokens of the same kind compare
lexically and are less than numeric tokens. Homebrew 7 compares tokens of
different kinds through the null token, so `1.0rc1` < `1.0` < `1.0a`-style
letter patches hold in both directions, and reads an Erlang release
(`R16B-2`) as a series and a number. `HEAD` versions are greater than everything. Equal
version strings are equal without tokenizing. `PkgVersion` is
`<version>[_<revision>]`, compared by version then revision. A formula is
outdated when, for the latest installed keg, either the API `version_scheme`
is greater than the keg's and the pkg_versions differ, or the schemes are
equal and the API pkg_version is greater; a keg that is the current version
but is neither linked nor opt-linked nor pinned also counts as outdated.
Pinned formulae are excluded from `upgrade` but shown by `outdated`.
A disabled formula or cask is never outdated. A HEAD keg is outdated only once
a stable release newer than the one it was built after exists
(`Formula#head_version_outdated?`); upgrading it, `--fetch-HEAD`, and a formula
that is still installed under its old name go to the Ruby `brew`.
`--minimum-version` looks at the kegs below that version instead.

## 9. Output formats

Verified against Homebrew 7.0.24 with `scripts/compat-check.sh`: everything the two tools
put on disk matches byte for byte — the symlink sets under `bin`, `lib`,
`share`, `opt` and `var/homebrew/linked`, and every `INSTALL_RECEIPT.json`
once `time`, `homebrew_version`, `source.path`, `built_on`,
`source_modified_time`, `compiler` and the order of `runtime_dependencies`
are normalized — and so does the stdout of `list --versions`, `leaves`,
`deps --tree` and `uses --installed`.
`info` agrees too, on every formula and cask compared, but for the
DIFFERENCEs below.

`info <formula>` (Homebrew 7; `[...]` marks what is not always there):

```
==> hello: stable 2.12.3 (bottled)[, HEAD] (Formula)[ [keg-only]]
Program providing model for GNU coding standards and practices
https://www.gnu.org/software/hello/
[Aliases: a, b]
[Old Names: c]
[Deprecated because it is not maintained upstream. It will be disabled on 2027-05-14.]
[Conflicts with:
  other (because both install `x` binaries)]
Not installed | Installed (on request) | Installed (as dependency)
[Tap: user/repo]
From: https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/h/hello.rb
License: GPL-3.0-or-later
[==> Installed Versions
hello 2.12.2 → 2.12.3 (8 files, 186KB) [Linked]]
==> Dependencies
Required (2): foo, bar
Recursive Runtime (2): 1 installed ✔, 1 not installed
[==> Requirements
Required: macOS >= 13]
[==> Options
--HEAD
	Install HEAD version]
[==> Caveats
...]
```

`Build (N):` appears only when the formula would be, or was, built from
source. An outdated formula's title is `==> jq: 1.8.1 → stable 1.8.2 (bottled)`.
`--verbose` adds the bottle's download and installed size (from the manifest),
each keg's path and `Poured from bottle using ... on <date> at <time>` line,
and `==> Binaries`. `--quiet`, and `--installed` without `--verbose`, print the
short summary. Sizes round half up to one decimal (`27MB`, `21.1MB`).

`info <cask>` has the same shape: `==> <token> (<name>): <version> (auto updates) (Cask)`,
then `==> Requirements`, `==> Languages`, and the artifacts grouped under
`==> Apps`, `==> Fonts`, `==> Manpages`, `==> Plugins` and `==> Artifacts`;
only the last two name the kind (`X.pkg (Pkg)`). Binaries and command wrappers
are listed by `--verbose` alone.

DIFFERENCES in `info`: there is no `==> Analytics` section (it needs the
network) and no `Missing libraries:` line (fastbrew has no linkage checker);
whether a service runs is read from its plist file, not from `launchctl`;
artifacts of one kind keep the cask's order, where Homebrew's unstable sort
swaps a few; `--verbose` does not print `Verifying checksum` for a cached
manifest. A formula's `Xcode` requirement is its own: Homebrew can repeat the
version of an earlier formula's when several are named.

DIFFERENCE: a poured keg's `sbom.spdx.json` is the one the bottle ships.
Homebrew merges the manifest's `sh.brew.sbom.supplement` into it.

`deprecate!` and `disable!` are resolved against today's date, exactly as
`deprecate_disable.rb` does. A `disable!` whose date has arrived makes the
formula disabled, which wins over any deprecation: installing is refused unless
`--force` is given. Before that date it only deprecates, and only when there is
no `deprecate!` stanza; a `deprecate!` with a future date does nothing yet. A
deprecated formula installs with a warning. DIFFERENCE: `install --dry-run`
of a disabled formula is refused too; Homebrew prints the plan and refuses only
the real install. The sentence after the reason is
`It was disabled on <date>.`, `It will be disabled on <date>.`, or, when only
`deprecate!` gives a date, `The estimated disable date is <date>.` (twelve
months later, left out once that has passed). The title's `stable <version>` is the spec's version, never
the `PkgVersion`: `libssh2` with revision 4 reads `stable 1.11.1`, while the
installed side of an upgrade arrow is the keg's `PkgVersion` (`1.11.1_4`). The formula path
in `From:` is `Formula/<first letter>/<name>.rb` (`Formula/lib/` for names
starting with `lib`? No: Homebrew uses sharded dirs: names starting with
`lib` go to `Formula/lib/`, otherwise `Formula/<first char>/`).

`From:` is built by `Info#github_info`/`github_remote_path` from the *tap's
configured remote* plus the file's path inside the tap: a remote matching
`(https?://|git(@|://))github.com[:/](.+)/(.+?)(\.git)?` becomes
`https://github.com/<user>/<repo>/blob/HEAD/<path>`, anything else is
`<remote>/<path>`. A tap formula therefore links into its own repository, and
its title is the full name (`==> user/repo/name: stable 1.2.3 (bottled) (Formula)`)
and a `Tap: user/repo` line comes before `From:`. `deps --tree` labels each
root with its full name. A bare name carried by more than one installed tap
is `TapFormulaAmbiguityError`:

```
Error: Formulae found in multiple taps:
       * aaa/one/bottled
       * bbb/two/bottled

Please use the fully-qualified name (e.g. aaa/one/bottled) to refer to a specific formula.
```

A name that is both a formula and a cask resolves to the formula with
``Warning: Treating x as a formula. For the cask, use homebrew/cask/x or
specify the `--cask` flag. To silence this message, use the `--formula`
flag.`` (`NamedArgs#package_conflicts_message`), suppressed by `-q`.

`link` prints `Linking <keg path>... N symlinks created.`, `unlink` prints
`Unlinking <keg path>... N symlinks removed.`, and `--dry-run` prints
`Would link:`/`Would remove:` followed by the paths. An already linked keg is
`Warning: Already linked: <keg path>` plus `To relink, run:\n  brew unlink
<name> && brew link [--force ]<name>`. A keg-only formula that macOS provides
is refused with `Warning: Did not link <name> because it would override
software provided by macOS.` and the keg-only hints; otherwise ``Warning: <name> is keg-only and must be
linked with `--force`.`` A missing keg is `Error: No such keg: <cellar>/<name>`.
`pin` on a formula that is not installed is `Error: <name> not installed` and
exits 1 (`ofail`); `unpin` prints the same text with `onoe`, which leaves the
exit status at 0.

`list`: names in columns like `ls -C` on a TTY, one per line otherwise.
`list --versions`: `name version [version ...]`. `outdated`: names; with
`--verbose`: `name (installed, installed) < current [pinned at x]`, and
`token (installed) != current` for a cask. It exits 1 when a named package is
outdated. `--json` means `--json=v2`; `v1` is refused. `--vulnerable` goes to
the Ruby `brew`. `upgrade` prints its plan as `==> Would upgrade 2 outdated
packages` (`1 requested outdated package` with names given), one
`name  old -> new` line each in columns (`Formatter.version_changes`), then
`==> 1 Pinned formula` and `==> 1 Deprecated or disabled package` sections;
`==> Upgraded 2 outdated packages` ends the run once two or more packages,
dependencies included, were installed. Formulae and casks share both lists. The
plan is printed by `--dry-run`, and, unless `--yes` or `HOMEBREW_NO_ASK` is
given, by an upgrade that goes beyond the names on the command line (a bare
`upgrade`, or one that changes dependencies). DIFFERENCE: Homebrew asks before it goes on when the plan holds packages that
were not named, if both ends are a terminal; fastbrew never asks. DIFFERENCE:
`upgrade <formula>` does not upgrade the outdated dependents of `<formula>`,
nor reinstall those with broken linkage; a bare `upgrade` upgrades them like
everything else. `install --dry-run` prints the same columns under `==>
Would install 1 formula:`, `==> Would upgrade 1 formula:` for those another
version is installed of, and `==> Would install 2 dependencies for <formula>:`.
Requested packages end in their download size, `(2.4MB)`; it comes from the
bottle manifest, which a plan therefore downloads, and is left out when that
fails. DIFFERENCE: a dependency shared by two of the named formulae, or named
itself, is listed once, not under each of them. Install progress:
`==> Fetching hello`, `==> Downloading https://ghcr.io/v2/homebrew/core/hello/manifests/sha256:<digest>`, `Already downloaded: <path>` or a progress bar, `==> Pouring hello--2.12.3.arm64_tahoe.bottle.1.tar.gz`, `🍺  /opt/homebrew/Cellar/hello/2.12.3: 8 files, 186KB`. `Pouring` names the bottle, not the hashed cache file it was read from. Dependencies print `==> Installing jq dependency: oniguruma (6.9.10)` (or `==> Upgrading jq dependency: oniguruma (6.9.9 -> 6.9.10)`), after `==> Installing dependencies for <formula>: a and b` when there are several, and `==> Installing jq` follows them; a formula without missing dependencies has no such line; with several formulae named, each gets its own heading listing only its own dependencies. DIFFERENCE: a formula that is both named on the command line and another named formula's dependency is installed once, as a requested formula, and is left out of the dependency headings and of `--dry-run`'s `Would install <n> dependencies for <formula>:` block. Homebrew builds one `FormulaInstaller` per named formula and lists such a formula in both places (its `print_dry_run_dependencies` takes a `skip_formula_names:` argument for exactly this, which `install` does not pass). Plan entries are keyed by full name, so `jq` and `user/repo/jq` stay two packages; because one rack cannot hold both, planning fails before anything is locked or fetched with `Error: Formulae with the same name from different taps cannot be installed at the same time:` followed by the two full names and a `brew uninstall <name>` hint. Homebrew has no message for the pair named in one run: it installs the first and then refuses the second in `install/check.rb` with "<name> was installed from the <tap> tap but you are trying to install it from the <tap> tap".

DIFFERENCE: fastbrew applies that same check to every command that acts on an
installed rack, not just `install`. `Formulary.to_rack` reduces a tap-qualified
reference to its basename, so Homebrew's `brew uninstall user/two/jq` removes
whatever `$CELLAR/jq` holds, including `user/one/jq`. fastbrew compares the
requested tap with the tap the keg's receipt records first, and refuses with

```text
Error: jq was installed from the user/one tap
but you are trying to uninstall it from the user/two tap.
Formulae with the same name from different taps cannot be installed at the same time.

To uninstall the installed formula, run:
  brew uninstall user/one/jq
```

The verb and the hint name the command (`install`, `reinstall`, `upgrade`,
`uninstall`, `link`, `unlink`, `pin`, `unpin`, `postinstall`). `fetch` is not
checked: it only downloads. A bare name keeps Homebrew's behavior of acting on
whatever the rack holds. Uninstall prints `Uninstalling /opt/homebrew/Cellar/hello/2.12.3... (8 files, 186KB)`, and `--force` prints the rack's *name*: `Uninstalling hello... (8 files, 186KB)`. A version left behind is reported as `<name> <versions> is|are still installed.` with the `--force` hint. `uninstall --dry-run` (Homebrew 7) prints `Would uninstall <name> <version>` and the links that would go. Naming a pinned formula is `Error: <name> is pinned. You must unpin it to uninstall.`; the other names are still uninstalled. `uninstall` and `cleanup` then uninstall the dependencies nothing needs any more, unless `HOMEBREW_NO_AUTOREMOVE` is set. `autoremove` only takes a formula whose receipts say it was not installed on request, keeps the build dependencies of what is built from source, and removes every version it has. Dependents block: `Error: Refusing to uninstall /opt/homebrew/Cellar/oniguruma/6.9.10\nbecause it is required by jq, which is currently installed.\nYou can override this and force removal with:\n  brew uninstall --ignore-dependencies oniguruma`.

Caveats come last, after the summary line and after `==> Cleanup`: `Homebrew::Install.finish_installation` cleans up and then calls
`Messages#display_messages(force_caveats: true)`, which prints one `==> Caveats`
heading, the shared completion and Emacs Lisp notices, and then each package's
own caveats under an `==> <name>` heading — even when only one package was
installed. `install/check.rb` decides the already-installed messages, and
whether each is `opoo` (`Warning:`) or `onoe` (`Error:`); `ofail`ed blocks
(a named pinned formula in `upgrade`, a failed `brew link` step) print their
text and make the command exit 1 without any extra line.

## 10. Environment variables honored

`HOMEBREW_PREFIX`, `HOMEBREW_CELLAR`, `HOMEBREW_REPOSITORY`,
`HOMEBREW_LIBRARY`, `HOMEBREW_CACHE`, `HOMEBREW_LOGS`, `HOMEBREW_TEMP`,
`HOMEBREW_API_DOMAIN`, `HOMEBREW_BOTTLE_DOMAIN`, `HOMEBREW_ARTIFACT_DOMAIN`,
`HOMEBREW_GITHUB_PACKAGES_TOKEN`, `HOMEBREW_GITHUB_PACKAGES_USER`,
`HOMEBREW_NO_AUTO_UPDATE`, `HOMEBREW_AUTO_UPDATE_SECS`,
`HOMEBREW_API_AUTO_UPDATE_SECS`, `HOMEBREW_NO_INSTALL_CLEANUP`,
`HOMEBREW_NO_INSTALL_UPGRADE`, `HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK`,
`HOMEBREW_NO_EMOJI`, `HOMEBREW_NO_COLOR`, `HOMEBREW_COLOR`, `NO_COLOR`,
`HOMEBREW_AUTO_UPDATE_QUIET`,
`HOMEBREW_NO_ENV_HINTS`, `HOMEBREW_VERBOSE`, `HOMEBREW_DEBUG`,
`HOMEBREW_CASK_OPTS`, `HOMEBREW_NO_SUDO`, `HOMEBREW_UPGRADE_GREEDY`,
`HOMEBREW_UPGRADE_GREEDY_CASKS`, `HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS`,
`HOMEBREW_NO_UPGRADE_QUIT_CASKS`, `HOMEBREW_NO_ASK`,
`HOMEBREW_DOWNLOAD_CONCURRENCY`, `HOMEBREW_CLEANUP_MAX_AGE_DAYS` (default 120),
`HOMEBREW_CLEANUP_PERIODIC_FULL_DAYS` (default 30),
`HOMEBREW_NO_CLEANUP_FORMULAE`, `HOMEBREW_NO_AUTOREMOVE`, `HOMEBREW_CURL_RETRIES`,
`HOMEBREW_NO_ANALYTICS` (fastbrew never sends analytics), `HOMEBREW_BAT`
(ignored), `HOMEBREW_INSTALL_BADGE`.

fastbrew-specific: `FASTBREW_BREW` (path to the Ruby `brew` for delegation),
`FASTBREW_REQUIRE_SANDBOX=1` (refuse the standard prefixes),
`FASTBREW_NO_DELEGATE=1` (fail instead of delegating), `FASTBREW_LOG`
(tracing filter).

`FASTBREW_REQUIRE_SANDBOX=1` also constrains delegation: `delegate::find_brew`
skips the `PATH` fallback entirely and refuses any candidate whose canonical
path lies under `/opt/homebrew`, `/usr/local` or
`/home/linuxbrew/.linuxbrew`, so only `FASTBREW_BREW` or a `brew` inside the
sandbox prefix is ever executed. `scripts/sandbox.sh` exports
`FASTBREW_NO_DELEGATE=1`, or `FASTBREW_BREW=<sandbox prefix>/bin/brew` once
`scripts/sandbox.sh brew` has cloned a Ruby Homebrew into the sandbox.

`HOMEBREW_AUTO_UPDATE_SECS` has no fixed default: 300 when a command names a
third-party tap package (`user/repo/name`), else 86400. `brew config` reports
every `HOMEBREW_*`/`FASTBREW_*` variable the user set, boolean ones as `set`
(`system_config.rb#homebrew_env_config`); fastbrew omits the `Clang`, `Git`
and `Curl` lines, which Homebrew produces by shelling out.

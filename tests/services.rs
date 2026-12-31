//! `services` integration tests. They only run inside `scripts/sandbox.sh`.
//!
//! Nothing here reaches the real launchd: a sandboxed fastbrew only runs the
//! stand-in `FASTBREW_LAUNCHCTL` names (`tests/support/launchctl.sh`), and no
//! `launchctl` at all without it.

use std::path::{Path, PathBuf};

use fastbrew::config::Config;
use fastbrew::model::FormulaEntry;
use fastbrew::services::{self, ServiceStatus};

mod support;
use support::{sandbox_config, skip_unless_sandbox, strip_ansi};

/// A formula whose service writes to `<prefix>/var/log`, like `black` does.
fn foo_entry() -> FormulaEntry {
    let mut entry: FormulaEntry = serde_json::from_value(serde_json::json!({
        "desc": "Test service",
        "homepage": "https://example.com/foo",
        "stable_version": "1.0",
        "service_run_args": [[
            "$HOMEBREW_PREFIX/opt/foo/bin/foo",
            "--config",
            "$HOMEBREW_PREFIX/etc/foo.conf"
        ]],
        "service_args": [
            [":run_type", ":immediate"],
            [":working_dir", "$HOMEBREW_PREFIX"],
            [":log_path", "$HOMEBREW_PREFIX/var/log/foo.log"],
            [":error_log_path", "$HOMEBREW_PREFIX/var/log/foo.log"],
            [":keep_alive", {":always": true}]
        ]
    }))
    .expect("entry");
    entry.name = "foo".to_string();
    entry.tap = "homebrew/core".to_string();
    entry
}

/// Create `Cellar/foo/1.0` with a receipt and the generated service files.
fn install_fake_keg(cfg: &Config, entry: &FormulaEntry) -> PathBuf {
    let keg = cfg.cellar.join(&entry.name).join("1.0");
    std::fs::create_dir_all(keg.join("bin")).expect("mkdir keg");
    std::fs::write(
        keg.join("INSTALL_RECEIPT.json"),
        serde_json::json!({
            "homebrew_version": fastbrew::HOMEBREW_COMPAT_VERSION,
            "used_options": [],
            "unused_options": [],
            "built_as_bottle": true,
            "poured_from_bottle": true,
            "loaded_from_api": true,
            "loaded_from_internal_api": true,
            "installed_as_dependency": false,
            "installed_on_request": true,
            "changed_files": [],
            "time": 1_700_000_000,
            "source_modified_time": 1_700_000_000,
            "compiler": "clang",
            "aliases": [],
            "runtime_dependencies": [],
            "source": {"tap": "homebrew/core", "path": null, "tap_git_head": null},
            "arch": "arm64",
            "built_on": null
        })
        .to_string(),
    )
    .expect("write receipt");
    services::plist::install_service_files(cfg, entry, &keg).expect("install service files");
    keg
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).expect("stat").permissions().mode() & 0o777
}

#[test]
fn generates_service_files_and_lists_them() {
    if skip_unless_sandbox() {
        return;
    }
    let cfg = sandbox_config();
    let entry = foo_entry();
    let keg = install_fake_keg(&cfg, &entry);

    // The plist and the systemd unit land in the keg with mode 0644.
    let plist_path = keg.join("sh.brew.foo.plist");
    let unit_path = keg.join("sh.brew.foo.service");
    assert!(plist_path.is_file(), "{} missing", plist_path.display());
    assert!(unit_path.is_file(), "{} missing", unit_path.display());
    assert_eq!(mode(&plist_path), 0o644);
    assert_eq!(mode(&unit_path), 0o644);

    let plist = std::fs::read_to_string(&plist_path).expect("read plist");
    assert!(plist.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
    assert!(plist.ends_with("</plist>\n"));
    assert!(plist.contains("<key>Label</key>\n\t<string>sh.brew.foo</string>"));
    assert!(plist.contains(&format!(
        "<string>{}/opt/foo/bin/foo</string>",
        cfg.prefix.display()
    )));
    assert!(plist.contains(&format!(
        "<key>StandardOutPath</key>\n\t<string>{}/var/log/foo.log</string>",
        cfg.prefix.display()
    )));
    assert!(plist.contains("<key>KeepAlive</key>\n\t<true/>"));
    assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));

    // `<prefix>/var/log` is created because the plist mentions it.
    assert!(cfg.prefix.join("var/log").is_dir());

    let unit = std::fs::read_to_string(&unit_path).expect("read unit");
    assert!(unit.starts_with("[Unit]\nDescription=Homebrew generated unit for foo\n"));
    assert!(unit.contains("Restart=on-failure"));

    // `services list` finds the keg's service and reports it as not loaded.
    let listed = services::list(&cfg).expect("list");
    let foo = listed
        .iter()
        .find(|s| s.name == "foo")
        .expect("foo is listed");
    assert_eq!(foo.status, ServiceStatus::None);
    assert_eq!(foo.label, "sh.brew.foo");
    assert!(!foo.loaded);
    assert!(!foo.running);
    assert!(!foo.registered);
    assert_eq!(foo.user, None);
    assert_eq!(foo.pid, None);
    assert_eq!(foo.file, plist_path);
    assert!(!foo.schedulable);

    // The table matches Homebrew's layout: the status column is 15 wide while
    // its header is 15 - 9 (the width of the colour escapes) wide.
    let only_foo: Vec<_> = listed.into_iter().filter(|s| s.name == "foo").collect();
    let table = strip_ansi(&services::format_list_table(&only_foo));
    assert_eq!(table, "Name Status User File\nfoo  none                 \n");

    let json: serde_json::Value =
        serde_json::from_str(&services::list_json(&only_foo)).expect("json");
    assert_eq!(json[0]["name"], "foo");
    assert_eq!(json[0]["status"], "none");
    assert_eq!(json[0]["user"], serde_json::Value::Null);
    assert_eq!(json[0]["exit_code"], serde_json::Value::Null);
    assert_eq!(json[0]["file"], plist_path.to_string_lossy().as_ref());

    std::fs::remove_dir_all(cfg.cellar.join("foo")).expect("cleanup");
}

#[test]
fn cron_service_is_schedulable() {
    if skip_unless_sandbox() {
        return;
    }
    let cfg = sandbox_config();
    let mut entry: FormulaEntry = serde_json::from_value(serde_json::json!({
        "stable_version": "2.0",
        "service_run_args": [["$HOMEBREW_PREFIX/opt/cronny/bin/cronny"]],
        "service_args": [[":run_type", ":cron"], [":cron", "25 6 * * *"]]
    }))
    .expect("entry");
    entry.name = "cronny".to_string();

    let keg = install_fake_keg(&cfg, &entry);
    // Timed services also get a systemd timer.
    assert!(keg.join("sh.brew.cronny.timer").is_file());

    let plist = std::fs::read_to_string(keg.join("sh.brew.cronny.plist")).expect("plist");
    assert!(
        plist.contains("<key>StartCalendarInterval</key>"),
        "{plist}"
    );
    assert!(
        plist.contains("<key>Hour</key>\n\t\t<integer>6</integer>"),
        "{plist}"
    );
    assert!(
        plist.contains("<key>Minute</key>\n\t\t<integer>25</integer>"),
        "{plist}"
    );

    let listed = services::list(&cfg).expect("list");
    let cronny = listed
        .iter()
        .find(|s| s.name == "cronny")
        .expect("cronny is listed");
    assert!(cronny.schedulable);
    let cron = cronny.cron.expect("cron");
    assert_eq!(
        (cron.hour, cron.minute, cron.day),
        (Some(6), Some(25), None)
    );
    assert_eq!(cronny.status, ServiceStatus::None);

    std::fs::remove_dir_all(cfg.cellar.join("cronny")).expect("cleanup");
}

// ---------------------------------------------------------------------------
// The `services` command itself
// ---------------------------------------------------------------------------

#[test]
fn services_command_prints_the_table_and_json() {
    let Some(sandbox) = support::Sandbox::new() else {
        eprintln!("no cached Homebrew API file available; skipping");
        return;
    };
    // A private prefix with one installed formula that ships a service.
    let cfg = Config::for_test(sandbox.prefix.parent().expect("sandbox root"));
    let entry = foo_entry();
    let keg = install_fake_keg(&cfg, &entry);

    // `print_table`: the status column is 15 wide, its header 15 - 9, so
    // without colour the rows trail nine spaces past the header.
    let table = sandbox.stdout(&["services", "list"]);
    assert_eq!(table, "Name Status User File\nfoo  none                 \n");
    // `--verbose`/`-q` do not change the table.
    assert_eq!(sandbox.stdout(&["services", "ls"]), table);

    let json: serde_json::Value =
        serde_json::from_str(&sandbox.stdout(&["services", "list", "--json"])).expect("json");
    assert_eq!(json[0]["name"], "foo");
    assert_eq!(json[0]["status"], "none");
    assert_eq!(
        json[0]["file"],
        keg.join("sh.brew.foo.plist").to_string_lossy().as_ref()
    );

    let info = strip_ansi(&sandbox.stdout(&["services", "info", "foo"]));
    assert_eq!(
        info,
        "foo (sh.brew.foo)\nRunning: false\nLoaded: false\nSchedulable: false\n"
    );
    let verbose = strip_ansi(&sandbox.stdout(&["services", "info", "-v", "foo"]));
    assert!(verbose.contains("Registered at login: false"), "{verbose}");
    assert!(verbose.contains("Command: "), "{verbose}");

    let all = sandbox.stdout(&["services", "info", "--all", "--json"]);
    let all: serde_json::Value = serde_json::from_str(&all).expect("json");
    assert_eq!(all[0]["name"], "foo");
    assert_eq!(all[0]["service_name"], "sh.brew.foo");

    // `services info` for a formula without a service reports every flag
    // false rather than failing, like `FormulaWrapper#to_hash`.
    sandbox.add_keg("jq", &support::api_pkg_version("jq"), true);
    let info = strip_ansi(&sandbox.stdout(&["services", "info", "jq"]));
    assert_eq!(
        info,
        "jq (sh.brew.jq)\nRunning: false\nLoaded: false\nSchedulable: false\n"
    );

    // `start` on a formula without a service is Homebrew's wording.
    let out = sandbox.run(&["services", "start", "jq"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        "Error: Invalid usage: Formula `jq` has not implemented #plist, #service or provided a locatable service file."
    );

    // `cleanup` has nothing to do in a fresh prefix.
    let out = sandbox.stdout(&["services", "cleanup"]);
    assert_eq!(
        out.trim(),
        "No unused user services or service files found."
    );
}

/// A private prefix whose fastbrew talks to `tests/support/launchctl.sh`.
struct Launchd {
    sandbox: support::Sandbox,
    state: PathBuf,
}

impl Launchd {
    fn new() -> Option<Launchd> {
        let sandbox = support::Sandbox::new()?;
        let state = sandbox.home.join("launchd");
        std::fs::create_dir_all(state.join("loaded")).expect("mkdir");
        Some(Launchd { sandbox, state })
    }

    /// Install a keg of `name` with the service files of the API's formula.
    fn install(&self, name: &str, version: &str) -> Option<PathBuf> {
        let entry = support::api_formula(name)?;
        let cfg = Config::for_test(self.sandbox.prefix.parent().expect("sandbox root"));
        self.sandbox.add_keg(name, version, true);
        let keg = cfg.cellar.join(name).join(version);
        services::plist::install_service_files(&cfg, &entry, &keg).expect("service files");
        Some(keg)
    }

    /// Standard output and error of `services ARGS`.
    fn run(&self, args: &[&str]) -> String {
        let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/launchctl.sh");
        let mut command = self.sandbox.cmd();
        command
            .arg("services")
            .args(args)
            .env("FASTBREW_LAUNCHCTL", stub)
            .env("FAKE_LAUNCHD", &self.state);
        for name in ["SSH_TTY", "SUDO_USER", "XDG_CONFIG_HOME"] {
            command
                .env_remove(name)
                .env_remove(format!("HOMEBREW_{name}"));
        }
        let out = command.output().expect("run fastbrew");
        strip_ansi(&format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }

    fn agent(&self, label: &str) -> PathBuf {
        let agents = self.sandbox.home.join("Library/LaunchAgents");
        agents.join(format!("{label}.plist"))
    }

    fn load(&self, label: &str, pid: u32) {
        std::fs::write(self.state.join("loaded").join(label), pid.to_string()).expect("load");
    }

    fn loaded(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.state.join("loaded")).expect("loaded");
        let mut labels: Vec<String> = entries
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        labels.sort();
        labels
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.state.join("log")).unwrap_or_default()
    }
}

macro_rules! launchd_or_skip {
    () => {
        match Launchd::new() {
            Some(launchd) => launchd,
            None => {
                eprintln!("no cached Homebrew API file available; skipping");
                return;
            }
        }
    };
}

#[test]
fn a_sandboxed_run_without_a_stand_in_leaves_launchd_alone() {
    let launchd = launchd_or_skip!();
    if launchd.install("redis", "1.0").is_none() {
        return;
    }
    let out = launchd.sandbox.run(&["services", "start", "redis"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("supported only on macOS or Linux"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn start_restart_and_stop_a_service() {
    let launchd = launchd_or_skip!();
    let Some(keg) = launchd.install("redis", "1.0") else {
        return;
    };
    let agent = launchd.agent("sh.brew.redis");

    assert_eq!(
        launchd.run(&["start", "redis"]),
        "==> Successfully started `redis` (label: sh.brew.redis)\n"
    );
    assert_eq!(mode(&agent), 0o644);
    assert_eq!(
        std::fs::read(&agent).expect("agent"),
        std::fs::read(keg.join("sh.brew.redis.plist")).expect("keg")
    );
    assert_eq!(
        launchd.run(&["start", "redis"]),
        "Service `redis` already started, use `brew services restart redis` to restart.\n"
    );
    let table = launchd.run(&["list"]);
    assert!(
        table.contains("started") && table.ends_with("sh.brew.redis.plist\n"),
        "{table}"
    );
    assert_eq!(
        launchd.run(&["kill", "redis"]),
        "Service `redis` is set to automatically restart and can't be killed.\n"
    );

    // One `bootout` finds the service still stopping and has to be repeated.
    std::fs::write(launchd.state.join("slow"), "").expect("slow");
    assert_eq!(
        launchd.run(&["restart", "redis"]),
        "Stopping `redis`... (might take a while)\n\
         ==> Successfully stopped `redis` (label: sh.brew.redis)\n\
         ==> Successfully started `redis` (label: sh.brew.redis)\n"
    );
    assert_eq!(launchd.log().matches("bootout").count(), 2);

    launchd.run(&["stop", "redis"]);
    assert!(!agent.exists());
    assert!(launchd.loaded().is_empty());
    assert_eq!(
        launchd.run(&["stop", "redis"]),
        "Warning: Service `redis` is not started.\n"
    );
}

#[test]
fn a_service_outlives_its_keg_until_it_is_stopped() {
    let launchd = launchd_or_skip!();
    if launchd.install("redis", "1.0").is_none() {
        return;
    }
    launchd.run(&["start", "redis"]);
    std::fs::remove_dir_all(launchd.sandbox.prefix.join("Cellar/redis")).expect("uninstall");
    assert_eq!(
        launchd.run(&["stop", "redis"]),
        "Stopping `redis`... (might take a while)\n\
         ==> Successfully stopped `redis` (label: sh.brew.redis)\n"
    );
    assert!(launchd.loaded().is_empty());
    assert!(!launchd.agent("sh.brew.redis").exists());
}

/// Kegs and services from before the label changed.
#[test]
fn restart_moves_a_service_to_the_new_label() {
    let launchd = launchd_or_skip!();
    let Some(keg) = launchd.install("redis", "1.0") else {
        return;
    };
    let new = keg.join("sh.brew.redis.plist");
    let text = std::fs::read_to_string(&new).expect("plist");
    std::fs::remove_file(&new).expect("remove");
    let old_text = text.replace("sh.brew.redis", "homebrew.mxcl.redis");
    std::fs::write(keg.join("homebrew.mxcl.redis.plist"), &old_text).expect("write");
    let old = launchd.agent("homebrew.mxcl.redis");
    std::fs::create_dir_all(old.parent().expect("agents")).expect("mkdir");
    std::fs::write(&old, &old_text).expect("write");
    launchd.load("homebrew.mxcl.redis", 77);

    assert_eq!(
        launchd.run(&["start", "redis"]),
        "Service `redis` is already loaded as `homebrew.mxcl.redis`; a service label \
         migration is pending. Use `brew services restart redis` to migrate to \
         `sh.brew.redis`.\n"
    );
    launchd.run(&["restart", "redis"]);
    assert_eq!(launchd.loaded(), ["sh.brew.redis"]);
    assert!(!old.exists());
    assert_eq!(
        std::fs::read_to_string(launchd.agent("sh.brew.redis")).expect("agent"),
        text
    );

    // `run` loads a rewritten copy and registers nothing; `restart` runs it again.
    launchd.run(&["stop", "redis"]);
    for command in ["run", "restart"] {
        let out = launchd.run(&[command, "redis"]);
        assert!(
            out.ends_with("==> Successfully ran `redis` (label: sh.brew.redis)\n"),
            "{out}"
        );
        assert!(!launchd.agent("sh.brew.redis").exists());
    }
    let loaded = std::fs::read_to_string(launchd.state.join("plists/sh.brew.redis"));
    assert_eq!(loaded.expect("loaded plist"), text);
}

#[test]
fn cleanup_stops_orphans_and_removes_unused_files() {
    let launchd = launchd_or_skip!();
    if launchd.install("redis", "1.0").is_none() {
        return;
    }
    launchd.run(&["start", "redis"]);
    launchd.load("homebrew.mxcl.jq", 5);
    launchd.load("sh.brew.no-such-formula", 6);
    for file in ["homebrew.old", "sh.brew.xz", "com.example.mine"] {
        std::fs::write(launchd.agent(file), "junk").expect("write");
    }

    let out = launchd.run(&["cleanup"]);
    for expected in [
        "Killing `jq`... (might take a while)\n\
         ==> Successfully killed `jq` (label: homebrew.mxcl.jq)\n",
        "Warning: Service sh.brew.no-such-formula not managed by `brew services` => skipping\n",
    ] {
        assert!(out.contains(expected), "{out}");
    }
    assert_eq!(out.matches("Removing unused service file: ").count(), 2);
    assert!(launchd.agent("sh.brew.redis").exists());
    assert!(launchd.agent("com.example.mine").exists());
    assert_eq!(launchd.log().matches("stop").count(), 1);
}

#[test]
fn a_service_for_startup_warns_when_the_user_starts_it() {
    let launchd = launchd_or_skip!();
    if launchd.install("unbound", "1.0").is_none() {
        return;
    }
    let out = launchd.run(&["start", "unbound"]);
    assert!(
        out.contains("Warning: `unbound` must be run as root to start at system startup.\n"),
        "{out}"
    );
}

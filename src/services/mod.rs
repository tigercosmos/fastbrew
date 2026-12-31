//! `services` command and launchd plist generation (`docs/COMPAT.md` 7).
//!
//! Port of `Library/Homebrew/services/{cli,formula_wrapper,formulae,system}.rb`
//! and `services/subcommand/*.rb`.
//!
//! Service definitions are read from the keg on disk (`Formula#launchd_service_path`),
//! not from the packages API, so `services list` never touches the index.

pub mod launchd;
pub mod plist;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::keg::{self, Keg};
use crate::model::FormulaEntry;
use crate::output;
use crate::version::PkgVersion;

/// `brew services`, used verbatim in Homebrew's messages (`Cli.bin`).
pub const BIN: &str = "brew services";

/// `Homebrew::Services::Cli.sudo_service_user`: the user `--sudo-service-user`
/// named, which only root can do.
pub type SudoUser<'a> = Option<&'a str>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceStatus {
    None,
    Started,
    Scheduled,
    Stopped,
    Error(i32),
    Other,
}

impl ServiceStatus {
    /// The symbol Homebrew prints and puts into `--json` output.
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceStatus::None => "none",
            ServiceStatus::Started => "started",
            ServiceStatus::Scheduled => "scheduled",
            ServiceStatus::Stopped => "stopped",
            ServiceStatus::Error(_) => "error",
            ServiceStatus::Other => "other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceInfo {
    pub name: String,
    pub label: String,
    pub status: ServiceStatus,
    pub user: Option<String>,
    /// Plist path in use (`~/Library/LaunchAgents/...` when loaded, else the keg plist).
    pub file: PathBuf,
    pub loaded: bool,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    /// `pid?`: the service has a live process.
    pub running: bool,
    /// `timed?`: the plist schedules the job (`StartInterval`/`StartCalendarInterval`).
    pub schedulable: bool,
    /// A service file exists in `~/Library/LaunchAgents` or `/Library/LaunchDaemons`.
    pub registered: bool,
    /// `path = ...` from `launchctl print`.
    pub loaded_file: Option<String>,
    pub command: Option<String>,
    pub working_dir: Option<String>,
    pub root_dir: Option<String>,
    pub log_path: Option<String>,
    pub error_log_path: Option<String>,
    pub interval: Option<i64>,
    pub cron: Option<plist::Cron>,
}

// ---------------------------------------------------------------------------
// keg discovery
// ---------------------------------------------------------------------------

/// A formula's service, as the installed keg defines it.
#[derive(Debug, Clone)]
pub struct KegService {
    pub name: String,
    /// The service file in the keg; it is missing for a formula that is not
    /// installed or has no service.
    pub plist_path: PathBuf,
    /// The label a new launch gets (`FormulaWrapper#service_name`). An older
    /// keg's file and a running service may still have the legacy one.
    pub label: String,
    /// Labels the service may have, that one first (`#service_names`).
    pub labels: Vec<String>,
    pub timed: bool,
    pub keep_alive: bool,
    pub require_root: bool,
    /// The definition that comes with a formula of the keg's version.
    definition: Option<plist::ServiceDef>,
    pub command: Option<String>,
    pub working_dir: Option<String>,
    pub root_dir: Option<String>,
    pub log_path: Option<String>,
    pub error_log_path: Option<String>,
    pub input_path: Option<String>,
    pub interval: Option<i64>,
    pub cron: Option<plist::Cron>,
}

/// The keg the service is read from and the path it is read through: `opt/<name>`
/// if it is there, else the newest keg (`Formula#any_installed_prefix`).
fn service_keg(cfg: &Config, name: &str) -> Option<(Keg, PathBuf)> {
    let mut kegs = keg::installed_kegs(cfg, name);
    if let Some(i) = kegs.iter().position(|keg| keg.is_optlinked(cfg)) {
        return Some((kegs.swap_remove(i), cfg.opt_record(name)));
    }
    let keg = kegs.pop()?;
    let path = keg.path.clone();
    Some((keg, path))
}

/// Locate the plist a keg ships, mirroring `Formula#launchd_service_paths` plus
/// the `source_dir.glob("*.plist")` fallback in `FormulaWrapper`.
fn keg_plist_path(keg_path: &Path, name: &str) -> Option<PathBuf> {
    let [canonical, legacy] = plist::default_labels(name);
    for label in [canonical, legacy, format!("{}{name}", plist::UNIT_PREFIX)] {
        let p = keg_path.join(format!("{label}.plist"));
        if p.is_file() {
            return Some(p);
        }
    }
    // A formula may name its service file itself (`service do name macos: ... end`),
    // so fall back to any plist in the keg root that is really a launchd job.
    let mut extras: Vec<PathBuf> = std::fs::read_dir(keg_path)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "plist") && p.is_file())
        .collect();
    extras.sort();
    extras.into_iter().find(|p| is_launchd_job(p))
}

/// A plist with both a `Label` and something to run is a launchd job.
fn is_launchd_job(path: &Path) -> bool {
    launchd::read_plist_dictionary(path).is_some_and(|d| {
        d.contains_key("Label") && (d.contains_key("ProgramArguments") || d.contains_key("Program"))
    })
}

/// Read the interesting keys out of an installed plist.
pub fn read_keg_service(cfg: &Config, name: &str) -> Option<KegService> {
    let (_, prefix) = service_keg(cfg, name)?;
    let plist_path = keg_plist_path(&prefix, name)?;
    let dict = launchd::read_plist_dictionary(&plist_path).unwrap_or_default();
    let get_str = |key: &str| Some(dict.get(key)?.as_string()?.to_string());
    let get_i64 = |key: &str| dict.get(key)?.as_signed_integer();

    let file_label = get_str("Label")
        .or_else(|| Some(plist_path.file_stem()?.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let defaults = plist::default_labels(name);
    let labels = if defaults.contains(&file_label)
        || file_label == format!("{}{name}", plist::UNIT_PREFIX)
    {
        defaults.to_vec()
    } else {
        vec![file_label]
    };

    let arguments: Vec<&str> = dict
        .get("ProgramArguments")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_string()).collect())
        .unwrap_or_default();
    let command = (!arguments.is_empty()).then(|| {
        let variables = dict
            .get("EnvironmentVariables")
            .and_then(|v| v.as_dictionary());
        let mut words: Vec<String> = variables
            .into_iter()
            .flatten()
            .filter(|(key, _)| *key != "PATH")
            .map(|(key, value)| format!("{key}=\"{}\"", value.as_string().unwrap_or_default()))
            .collect();
        words.extend(arguments.iter().map(|a| crate::shell::sh_quote(a)));
        words.join(" ")
    });
    let cron = dict
        .get("StartCalendarInterval")
        .and_then(|v| v.as_dictionary())
        .map(|d| {
            let field = |key: &str| d.get(key)?.as_signed_integer();
            plist::Cron {
                minute: field("Minute"),
                hour: field("Hour"),
                day: field("Day"),
                month: field("Month"),
                weekday: field("Weekday"),
            }
        });
    let interval = get_i64("StartInterval");
    let keep_alive = dict
        .get("KeepAlive")
        .is_some_and(|v| v.as_boolean() != Some(false));

    Some(KegService {
        name: name.to_string(),
        plist_path,
        label: labels[0].clone(),
        labels,
        timed: interval.is_some() || cron.is_some(),
        keep_alive,
        // The plist does not say; `with_formula` knows.
        require_root: false,
        definition: None,
        command,
        working_dir: get_str("WorkingDirectory"),
        root_dir: get_str("RootDirectory"),
        log_path: get_str("StandardOutPath"),
        error_log_path: get_str("StandardErrorPath"),
        input_path: get_str("StandardInPath"),
        interval,
        cron,
    })
}

/// `FormulaWrapper.new(formula)`: a service that need not be installed, since
/// one can keep running after its keg is gone.
pub fn formula_service(cfg: &Config, formula: &FormulaEntry) -> KegService {
    let name = &formula.name;
    let mut service = read_keg_service(cfg, name).unwrap_or_else(|| {
        let labels = plist::plist_labels(formula);
        KegService {
            name: name.clone(),
            plist_path: service_keg(cfg, name)
                .map_or_else(|| cfg.opt_record(name), |(_, prefix)| prefix)
                .join(format!("{}.plist", labels[0])),
            label: labels[0].clone(),
            labels,
            timed: false,
            keep_alive: false,
            require_root: false,
            definition: None,
            command: None,
            working_dir: None,
            root_dir: None,
            log_path: None,
            error_log_path: None,
            input_path: None,
            interval: None,
            cron: None,
        }
    });
    let Some(definition) = plist::ServiceDef::from_formula(cfg, formula) else {
        return service;
    };
    service.require_root = definition.require_root;
    // `FormulaWrapper#load_service`: another version's keg goes by what it was
    // installed with.
    let current = service_keg(cfg, name)
        .is_some_and(|(keg, _)| keg.version == PkgVersion::parse(&formula.pkg_version()));
    if current {
        service.working_dir.clone_from(&definition.working_dir);
        service.root_dir.clone_from(&definition.root_dir);
        service.input_path.clone_from(&definition.input_path);
        service.log_path.clone_from(&definition.log_path);
        service
            .error_log_path
            .clone_from(&definition.error_log_path);
        service.definition = Some(definition);
    }
    service
}

/// Every installed formula that ships a service file, sorted by name.
pub fn installed_services(cfg: &Config) -> Vec<KegService> {
    let mut out: Vec<KegService> = keg::installed_formula_names(cfg)
        .iter()
        .filter_map(|name| read_keg_service(cfg, name))
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

impl KegService {
    /// `FormulaWrapper#destinations`: where `start` puts the service file, and
    /// where one with the legacy label may be.
    fn destinations(&self, cfg: &Config) -> Vec<PathBuf> {
        self.files_in(&launchd::dest_dir(cfg))
    }

    fn files_in(&self, dir: &Path) -> Vec<PathBuf> {
        self.labels
            .iter()
            .map(|label| dir.join(format!("{label}.plist")))
            .collect()
    }

    fn file_present_in(&self, dir: &Path) -> bool {
        self.files_in(dir).iter().any(|p| p.exists())
    }

    /// `FormulaWrapper#service_file_present?`.
    fn file_present(&self, cfg: &Config) -> bool {
        self.file_present_in(&launchd::boot_path())
            || self.file_present_in(&launchd::user_path(cfg))
    }

    /// `FormulaWrapper#registered_destination`.
    fn registered_destination(&self, cfg: &Config, active: &str) -> PathBuf {
        let mut files = self.destinations(cfg);
        files.insert(0, launchd::dest_dir(cfg).join(format!("{active}.plist")));
        files
            .iter()
            .find(|p| p.exists())
            .unwrap_or(&files[1])
            .clone()
    }

    /// `FormulaWrapper#owner`.
    fn owner(&self, cfg: &Config, registered: &Path) -> Option<String> {
        if registered.exists() {
            if let Some(user) = launchd::read_plist_string(registered, "UserName") {
                return Some(user);
            }
            if registered.starts_with(launchd::boot_path()) {
                return Some("root".to_string());
            }
            return launchd::current_user();
        }
        if self.file_present_in(&launchd::boot_path()) {
            return Some("root".to_string());
        }
        self.file_present_in(&launchd::user_path(cfg))
            .then(launchd::current_user)
            .flatten()
    }

    fn path_dirs(&self, cfg: &Config) -> Vec<PathBuf> {
        let def = plist::ServiceDef {
            working_dir: self.working_dir.clone(),
            root_dir: self.root_dir.clone(),
            input_path: self.input_path.clone(),
            log_path: self.log_path.clone(),
            error_log_path: self.error_log_path.clone(),
            ..Default::default()
        };
        self.definition.as_ref().unwrap_or(&def).path_dirs(cfg)
    }

    /// `FormulaWrapper#launchctl_service_names`: the labels to look for, which
    /// include whatever the service files in place really contain.
    fn known_labels(&self, cfg: &Config) -> Vec<String> {
        let mut labels = self.labels.clone();
        let files = [self.plist_path.clone()];
        for file in files.iter().chain(&self.destinations(cfg)) {
            if let Some(label) = launchd::read_plist_label(file)
                && !labels.contains(&label)
            {
                labels.push(label);
            }
        }
        labels
    }

    /// `FormulaWrapper#loaded_service_names`.
    fn loaded_labels(&self, cfg: &Config) -> Vec<String> {
        let mut labels = self.known_labels(cfg);
        labels.retain(|label| launchd::service_loaded(label));
        labels
    }

    /// `FormulaWrapper#service_contents`: what the service file should hold
    /// now, with today's label and the user's environment overrides.
    fn contents(&self, cfg: &Config) -> Result<Vec<u8>> {
        if let Some(definition) = &self.definition {
            return Ok(definition.to_plist(cfg).into_bytes());
        }
        let data = std::fs::read(&self.plist_path)?;
        if !self.is_generated() {
            return Ok(data);
        }
        Ok(plist::refresh(cfg, &data, &self.name, &self.label).unwrap_or(data))
    }

    /// `FormulaWrapper#service_file_generated?`: Homebrew wrote the file, as
    /// opposed to the package shipping it.
    fn is_generated(&self) -> bool {
        self.definition.is_some() || self.labels.len() > 1
    }

    /// What launchd says about the service, if any of its labels is loaded:
    /// the first one, unless a later one has a process
    /// (`FormulaWrapper#status_output_success_type`).
    ///
    /// `loaded` is the label set from [`launchd::loaded_labels`], which saves
    /// the probes for services it does not have. Root services are not in a
    /// user's `launchctl list`, so one with a plist in `/Library/LaunchDaemons`
    /// is probed anyway.
    fn status(
        &self,
        cfg: &Config,
        loaded: Option<&BTreeSet<String>>,
    ) -> Option<(launchd::Status, launchd::PrintInfo)> {
        let mut probe = self.known_labels(cfg);
        if let Some(loaded) = loaded
            && !self.file_present_in(&launchd::boot_path())
        {
            probe.retain(|label| loaded.contains(label));
        }
        let mut status = None;
        for label in probe {
            let Some(found) = launchd::find_service(&label) else {
                continue;
            };
            let parsed = found.info();
            if parsed.pid.is_some_and(|pid| pid > 0) {
                return Some((found, parsed));
            }
            status = status.or(Some((found, parsed)));
        }
        status
    }

    /// The label that has a process (`#pid?` and `#active_service_name`).
    fn running_label(&self, cfg: &Config) -> Option<String> {
        self.status(cfg, None)
            .filter(|(_, info)| info.pid.is_some_and(|pid| pid > 0))
            .map(|(status, _)| status.label)
    }

    /// Homebrew's `to_hash`.
    pub fn info(&self, cfg: &Config) -> ServiceInfo {
        self.info_with(cfg, None)
    }

    fn info_with(&self, cfg: &Config, loaded: Option<&BTreeSet<String>>) -> ServiceInfo {
        let status = self.status(cfg, loaded);
        let loaded = status.is_some();
        let (label, parsed) = match status {
            Some((status, parsed)) => (status.label, parsed),
            None => (self.label.clone(), Default::default()),
        };
        let running = parsed.pid.is_some_and(|pid| pid > 0);
        let exit_code = parsed.last_exit_code;
        let state = match exit_code {
            _ if running => ServiceStatus::Started,
            _ if !loaded => ServiceStatus::None,
            Some(0) if self.timed => ServiceStatus::Scheduled,
            Some(0) => ServiceStatus::Stopped,
            Some(code) => ServiceStatus::Error(code),
            None => ServiceStatus::Other,
        };

        let registered = self.file_present(cfg);
        let destination = self.registered_destination(cfg, &label);
        ServiceInfo {
            name: self.name.clone(),
            label,
            status: state,
            user: self.owner(cfg, &destination),
            file: if registered {
                destination
            } else {
                self.plist_path.clone()
            },
            loaded,
            pid: parsed.pid,
            exit_code,
            running,
            schedulable: self.timed,
            registered,
            loaded_file: parsed.path,
            command: match &self.definition {
                Some(definition) => Some(definition.manual_command(cfg)),
                None => self.command.clone(),
            },
            working_dir: self.working_dir.clone(),
            root_dir: self.root_dir.clone(),
            log_path: self.log_path.clone(),
            error_log_path: self.error_log_path.clone(),
            interval: self.interval,
            cron: self.cron,
        }
    }
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

/// All installed formulae that ship a service, with their current status.
///
/// One `launchctl list` tells us which labels are loaded at all, so the
/// per-label `launchctl print` probes only run for services that are.
pub fn list(cfg: &Config) -> Result<Vec<ServiceInfo>> {
    Ok(available_services(cfg, None, false))
}

/// `Cli.report_service_running_or_loaded?`: true when there is nothing to do.
fn report_running_or_loaded(cfg: &Config, svc: &KegService, running_status: &str) -> bool {
    let name = &svc.name;
    let running = svc.running_label(cfg);
    let status = if running.is_some() {
        running_status
    } else {
        "loaded"
    };
    let is_running = running.is_some();
    let other_label = match running {
        Some(label) => Some(label).filter(|label| *label != svc.label),
        None => svc
            .loaded_labels(cfg)
            .into_iter()
            .find(|label| *label != svc.label),
    };
    match other_label {
        Some(label) if svc.is_generated() && svc.labels.contains(&label) => println!(
            "Service `{name}` is already loaded as `{label}`; a service label migration is \
             pending. Use `{BIN} restart {name}` to migrate to `{}`.",
            svc.label
        ),
        Some(label) => println!(
            "Service `{name}` already {status} (label: {label}), use `{BIN} restart {name}` to restart."
        ),
        None if is_running => {
            println!("Service `{name}` already {status}, use `{BIN} restart {name}` to restart.")
        }
        None => return false,
    }
    true
}

/// `Cli.remove_service_files`.
fn remove_service_files(cfg: &Config, svc: &KegService) -> Result<()> {
    for file in svc.destinations(cfg) {
        if file.exists() {
            std::fs::remove_file(&file)?;
        }
    }
    Ok(())
}

/// The keg must have something to load, or `start` and `run` cannot go on.
fn require_service_file(cfg: &Config, svc: &KegService) -> Result<()> {
    let name = &svc.name;
    if keg::installed_kegs(cfg, name).is_empty() {
        return Err(Error::user(format!("Formula `{name}` is not installed.")));
    }
    if !svc.plist_path.is_file() {
        return Err(Error::user(format!(
            "Invalid usage: Formula `{name}` has not implemented #plist, #service or provided a locatable service file."
        )));
    }
    Ok(())
}

/// `Cli.install_service_file`: write the plist to its destination, replacing
/// one with the legacy label, and set `UserName` when `--sudo-service-user`
/// gave one.
fn install_service_file(
    cfg: &Config,
    svc: &KegService,
    sudo_user: SudoUser<'_>,
) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut data = svc.contents(cfg)?;
    if let Some(user) = sudo_user {
        output::ohai(&format!("Setting username in {} to: {user}", svc.label));
        let text = String::from_utf8_lossy(&data).into_owned();
        data = plist::set_plist_user(&text, user).into_bytes();
    }
    remove_service_files(cfg, svc)?;
    let dir = launchd::dest_dir(cfg);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{}.plist", svc.label));
    keg::atomic_write(&dest, &data)?;
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644))?;
    Ok(dest)
}

/// The checks and directories `Cli.service_load` starts with.
fn prepare_load(
    cfg: &Config,
    svc: &KegService,
    function: &str,
    sudo_user: SudoUser<'_>,
) -> Result<()> {
    let name = &svc.name;
    if launchd::is_root() && !svc.require_root && sudo_user.is_none() {
        output::opoo(&format!(
            "`{name}` must be run as non-root to start at user login.\n\
             The service will run as root unless configured otherwise."
        ));
    } else if !launchd::is_root() && svc.require_root {
        output::opoo(&format!(
            "`{name}` must be run as root to start at system startup."
        ));
    }
    if let Some(user) = sudo_user
        && !launchd::user_exists(user)
    {
        return Err(Error::user(format!(
            "Cannot {function} `{name}` as `{user}` is not a user!"
        )));
    }
    for dir in svc.path_dirs(cfg) {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// `start`: load the service and have it load again at login (or boot).
pub fn start(cfg: &Config, svc: &KegService, sudo_user: SudoUser<'_>) -> Result<()> {
    if report_running_or_loaded(cfg, svc, "started") {
        return Ok(());
    }
    require_service_file(cfg, svc)?;
    let dest = install_service_file(cfg, svc, sudo_user)?;
    if cfg.verbose {
        output::ohai(&format!("Generated service file for {}:", svc.name));
        let text = std::fs::read(&dest)?;
        let text = String::from_utf8_lossy(&text).replace('\n', "\n   ");
        println!("   {text}\n");
    }
    prepare_load(cfg, svc, "start", sudo_user)?;

    let label = launchd::read_plist_label(&dest).unwrap_or_else(|| svc.label.clone());
    let domain = launchd::domain_target();
    launchd::enable(&domain, &label)?;
    launchd::bootstrap(&domain, &dest)?;
    output::ohai(&format!(
        "Successfully started `{}` (label: {label})",
        svc.name
    ));
    Ok(())
}

/// `run`: load the service until the user logs out.
pub fn run(cfg: &Config, svc: &KegService, sudo_user: SudoUser<'_>) -> Result<()> {
    let name = &svc.name;
    if report_running_or_loaded(cfg, svc, "running") {
        return Ok(());
    }
    if launchd::is_root() {
        println!("Service `{name}` cannot be run as root.");
        println!("Run it as your own user or use `{BIN} start {name}`.");
        return Ok(());
    }
    require_service_file(cfg, svc)?;
    prepare_load(cfg, svc, "run", sudo_user)?;

    // launchd reads the file while it loads it, so one that differs from the
    // keg's only has to last that long.
    let contents = svc.contents(cfg)?;
    let mut file = svc.plist_path.clone();
    let mut temporary = None;
    if contents != std::fs::read(&file)? {
        let staged = tempfile::Builder::new()
            .prefix(&svc.label)
            .suffix(".plist")
            .tempfile()?;
        std::fs::write(staged.path(), &contents)?;
        file = staged.path().to_path_buf();
        temporary = Some(staged);
    }
    let label = launchd::read_plist_label(&file).unwrap_or_else(|| svc.label.clone());
    launchd::bootstrap(&launchd::domain_target(), &file)?;
    drop(temporary);
    output::ohai(&format!("Successfully ran `{name}` (label: {label})"));
    Ok(())
}

/// `stop`, whose `--max-wait` defaults to a minute.
pub fn stop(cfg: &Config, svc: &KegService, _: SudoUser<'_>) -> Result<()> {
    stop_service(cfg, svc, 60)
}

/// `Cli.stop_service`.
fn stop_service(cfg: &Config, svc: &KegService, max_wait: u64) -> Result<()> {
    let name = &svc.name;
    let labels = svc.loaded_labels(cfg);
    if labels.is_empty() {
        remove_service_files(cfg, svc)?;
        if svc.file_present(cfg) {
            let owner = svc.info(cfg).user.unwrap_or_default();
            let sudo = if launchd::is_root() { "" } else { "sudo " };
            return Err(Error::user(format!(
                "Service `{name}` is started as `{owner}`. Try:\n  {sudo}{BIN} stop {name}"
            )));
        }
        let domain = launchd::domain_target();
        match svc
            .labels
            .iter()
            .find(|label| launchd::try_bootout(&domain, label))
        {
            Some(label) => {
                output::ohai(&format!("Successfully stopped `{name}` (label: {label})"));
            }
            None => output::opoo(&format!("Service `{name}` is not started.")),
        }
        return Ok(());
    }

    println!("Stopping `{name}`... (might take a while)");
    for label in &labels {
        launchd::bootout_and_wait(label, max_wait);
    }
    let joined = labels.join(", ");
    if labels.iter().any(|label| launchd::service_loaded(label)) {
        output::opoo(&format!("Unable to stop `{name}` (label: {joined})"));
    } else {
        remove_service_files(cfg, svc)?;
        output::ohai(&format!("Successfully stopped `{name}` (label: {joined})"));
    }
    Ok(())
}

/// `restart`: stop every loaded service first, then start them all.
pub fn restart(cfg: &Config, services: &[KegService], sudo_user: SudoUser<'_>) -> Result<()> {
    let mut ran = Vec::new();
    let mut started = Vec::new();
    for svc in services {
        let loaded = !svc.loaded_labels(cfg).is_empty();
        // A loaded-but-unregistered service was `run`, so it is `run` again.
        if loaded && !svc.file_present(cfg) {
            ran.push(svc);
        } else {
            started.push(svc);
        }
        if loaded {
            stop_service(cfg, svc, 0)?;
        }
    }
    for svc in ran {
        run(cfg, svc, sudo_user)?;
    }
    for svc in started {
        start(cfg, svc, sudo_user)?;
    }
    Ok(())
}

/// `Cli.kill`: stop the process and leave the service loaded.
pub fn kill(cfg: &Config, svc: &KegService, _: SudoUser<'_>) -> Result<()> {
    let name = &svc.name;
    if svc.running_label(cfg).is_none() {
        println!("Service `{name}` is not started.");
        return Ok(());
    }
    if svc.keep_alive {
        println!("Service `{name}` is set to automatically restart and can't be killed.");
        return Ok(());
    }
    println!("Killing `{name}`... (might take a while)");
    let labels = svc.loaded_labels(cfg);
    for label in &labels {
        launchd::stop(label);
    }
    let joined = labels.join(", ");
    if svc.running_label(cfg).is_some() {
        output::opoo(&format!("Unable to kill `{name}` (label: {joined})"));
    } else {
        output::ohai(&format!("Successfully killed `{name}` (label: {joined})"));
    }
    Ok(())
}

/// `Formulae.available_services`: every installed formula with a service,
/// optionally filtered by whether launchd has it loaded.
pub fn available_services(cfg: &Config, loaded: Option<bool>, skip_root: bool) -> Vec<ServiceInfo> {
    let services = installed_services(cfg);
    if services.is_empty() {
        return vec![];
    }
    let known = launchd::loaded_labels();
    services
        .iter()
        .map(|s| s.info_with(cfg, Some(&known)))
        .filter(|s| loaded.is_none_or(|want| s.loaded == want))
        .filter(|s| !skip_root || s.user.as_deref() != Some("root"))
        .collect()
}

/// The formula name in a label Homebrew gives (`FormulaWrapper.from`).
fn formula_name(label: &str) -> Option<&str> {
    [
        plist::PLIST_PREFIX,
        plist::CANONICAL_PREFIX,
        plist::UNIT_PREFIX,
    ]
    .iter()
    .find_map(|prefix| label.strip_prefix(prefix))
    .filter(|name| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_+-.@".contains(c))
    })
}

/// `cleanup`: stop services without a service file, then remove the service
/// files of services that are not loaded.
pub fn cleanup(cfg: &Config, formula: &dyn Fn(&str) -> Option<FormulaEntry>) -> Result<()> {
    let dir = launchd::dest_dir(cfg);
    let mut cleaned = false;

    // `Cli.kill_orphaned_services`.
    let mut orphans = Vec::new();
    for label in launchd::loaded_labels() {
        let Some(name) = formula_name(&label) else {
            continue;
        };
        let Some(formula) = formula(name) else {
            output::opoo(&format!(
                "Service {label} not managed by `{BIN}` => skipping"
            ));
            continue;
        };
        if !dir.join(format!("{label}.plist")).is_file() {
            let mut service = formula_service(cfg, &formula);
            service.label.clone_from(&label);
            service.labels = vec![label];
            orphans.push(service);
        }
    }
    for service in &orphans {
        kill(cfg, service, None)?;
        cleaned = true;
    }

    // `Cli.remove_unused_service_files`.
    let running = launchd::loaded_labels();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            (base.starts_with(plist::UNIT_PREFIX) || base.starts_with(plist::CANONICAL_PREFIX))
                && [".plist", ".service", ".timer"]
                    .iter()
                    .any(|extension| base.ends_with(extension))
        })
        .collect();
    files.sort();
    for file in files {
        let label = launchd::read_plist_label(&file);
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        if running.contains(label.as_deref().unwrap_or(&stem))
            || label.is_some_and(|label| launchd::service_loaded(&label))
        {
            continue;
        }
        println!("Removing unused service file: {}", file.display());
        std::fs::remove_file(&file)?;
        cleaned = true;
    }

    if !cleaned {
        let kind = if launchd::is_root() { "system" } else { "user" };
        println!("No unused {kind} services or service files found.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// output formats (COMPAT 7)
// ---------------------------------------------------------------------------

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const DEFAULT: &str = "\x1b[39m";

fn tty(code: &str) -> &str {
    if output::color_enabled() { code } else { "" }
}

/// `ListSubcommand.get_status_string`: the status cell, colours included.
fn status_cell(status: &ServiceStatus) -> String {
    let (color, text) = match status {
        ServiceStatus::Started => (GREEN, "started"),
        ServiceStatus::Scheduled => (GREEN, "scheduled"),
        ServiceStatus::Stopped => (DEFAULT, "stopped"),
        ServiceStatus::None => (DEFAULT, "none"),
        // Homebrew pads `error` with two spaces inside the colour escape.
        ServiceStatus::Error(_) => (RED, "error  "),
        ServiceStatus::Other => (YELLOW, "other"),
    };
    format!("{}{text}{}", tty(color), tty(RESET))
}

/// Ruby's `%-<width>.<width>s`: pad on the right, truncate to `width` characters.
fn pad(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= width {
        return chars[..width].iter().collect();
    }
    let mut out: String = s.to_string();
    out.extend(std::iter::repeat_n(' ', width - chars.len()));
    out
}

/// `brew services list` as a table (`ListSubcommand.print_table`).
///
/// The status column is 15 wide because Homebrew sizes it for the nine bytes of
/// colour escapes; without colour the header and the rows are offset by nine
/// spaces, exactly as Homebrew prints it.
pub fn format_list_table(services: &[ServiceInfo]) -> String {
    if services.is_empty() {
        return String::new();
    }
    let rows: Vec<(String, String, Option<String>, Option<String>)> = services
        .iter()
        .map(|s| {
            let mut status = status_cell(&s.status);
            if let ServiceStatus::Error(code) = s.status {
                status.push_str(&code.to_string());
            }
            let file = if s.loaded {
                Some(tildify(&s.file.to_string_lossy()))
            } else {
                None
            };
            (s.name.clone(), status, s.user.clone(), file)
        })
        .collect();

    let longest_name = rows
        .iter()
        .map(|r| r.0.chars().count())
        .chain([4])
        .max()
        .unwrap();
    let longest_status = rows
        .iter()
        .map(|r| r.1.chars().count())
        .chain([15])
        .max()
        .unwrap();
    let longest_user = rows
        .iter()
        .filter_map(|r| r.2.as_ref().map(|u| u.chars().count()))
        .chain([4])
        .max()
        .unwrap();

    let mut out = String::new();
    out.push_str(&format!(
        "{}{} {} {} File{}\n",
        tty(BOLD),
        pad("Name", longest_name),
        pad("Status", longest_status - 9),
        pad("User", longest_user),
        tty(RESET)
    ));
    for (name, status, user, file) in rows {
        out.push_str(&format!(
            "{} {} {} {}\n",
            pad(&name, longest_name),
            pad(&status, longest_status),
            pad(user.as_deref().unwrap_or(""), longest_user),
            file.unwrap_or_default()
        ));
    }
    out
}

/// Replace the home directory with `~`, like `print_table` does.
fn tildify(path: &str) -> String {
    match dirs::home_dir() {
        Some(home) if !home.as_os_str().is_empty() => path.replace(&*home.to_string_lossy(), "~"),
        _ => path.to_string(),
    }
}

/// `brew services list --json` (`ListSubcommand.print_json`).
pub fn list_json(services: &[ServiceInfo]) -> String {
    let rows: Vec<serde_json::Value> = services
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "status": s.status.as_str(),
                "user": s.user,
                "file": s.file.to_string_lossy(),
                "exit_code": s.exit_code,
            })
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".to_string())
}

/// `brew services info` for one service (`InfoSubcommand.output`).
pub fn format_info(service: &ServiceInfo, verbose: bool) -> String {
    let b = |v: bool| -> String {
        if !output::stdout_is_tty() || std::env::var_os("HOMEBREW_NO_EMOJI").is_some() {
            return v.to_string();
        }
        if v {
            format!("{}{}✔{}", tty(BOLD), tty(GREEN), tty(RESET))
        } else {
            format!("{}{}✘{}", tty(BOLD), tty(RED), tty(RESET))
        }
    };
    let mut out = format!(
        "{}{}{} ({})\n",
        tty(BOLD),
        service.name,
        tty(RESET),
        service.label
    );
    out.push_str(&format!("Running: {}\n", b(service.running)));
    out.push_str(&format!("Loaded: {}\n", b(service.loaded)));
    out.push_str(&format!("Schedulable: {}\n", b(service.schedulable)));
    if let Some(pid) = service.pid {
        out.push_str(&format!(
            "User: {}\n",
            service.user.clone().unwrap_or_default()
        ));
        out.push_str(&format!("PID: {pid}\n"));
    }
    if !verbose {
        return out;
    }
    out.push_str(&format!("File: {} {}\n", service.file.display(), b(true)));
    out.push_str(&format!("Registered at login: {}\n", b(service.registered)));
    if let Some(c) = &service.command {
        out.push_str(&format!("Command: {c}\n"));
    }
    if let Some(c) = &service.working_dir {
        out.push_str(&format!("Working directory: {c}\n"));
    }
    if let Some(c) = &service.root_dir {
        out.push_str(&format!("Root directory: {c}\n"));
    }
    if let Some(c) = &service.log_path {
        out.push_str(&format!("Log: {c}\n"));
    }
    if let Some(c) = &service.error_log_path {
        out.push_str(&format!("Error log: {c}\n"));
    }
    if let Some(c) = service.interval {
        out.push_str(&format!("Interval: {c}s\n"));
    }
    if let Some(c) = &service.cron {
        let fields = c.fields().map(|(name, value)| match value {
            Some(n) => format!("{name}: {n}"),
            None => format!("{name}: \"*\""),
        });
        out.push_str(&format!("Cron: {{{}}}\n", fields.join(", ")));
    }
    out
}

/// `brew services info --json`: the whole `to_hash`.
pub fn info_json(services: &[ServiceInfo]) -> String {
    let rows: Vec<serde_json::Value> = services
        .iter()
        .map(|s| {
            let mut row = serde_json::json!({
                "name": s.name,
                "service_name": s.label,
                "running": s.running,
                "loaded": s.loaded,
                "schedulable": s.schedulable,
                "pid": s.pid,
                "exit_code": s.exit_code,
                "user": s.user,
                "status": s.status.as_str(),
                "file": s.file.to_string_lossy(),
                "registered": s.registered,
                "loaded_file": s.loaded_file,
            });
            // A formula without a service has none of the rest.
            if let (Some(command), Some(row)) = (&s.command, row.as_object_mut()) {
                let cron = s.cron.map(|cron| {
                    cron.fields()
                        .into_iter()
                        .map(|(name, value)| {
                            let value = value.map_or_else(|| "*".into(), serde_json::Value::from);
                            (name.to_string(), value)
                        })
                        .collect::<serde_json::Map<_, _>>()
                });
                row.insert("command".into(), command.as_str().into());
                row.insert("working_dir".into(), s.working_dir.as_deref().into());
                row.insert("root_dir".into(), s.root_dir.as_deref().into());
                row.insert("log_path".into(), s.log_path.as_deref().into());
                row.insert("error_log_path".into(), s.error_log_path.as_deref().into());
                row.insert("interval".into(), s.interval.into());
                row.insert("cron".into(), cron.into());
            }
            row
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A `Config` pointing at an arbitrary prefix, bypassing the sandbox guard
    /// (unit tests never touch the filesystem through it).
    pub fn config_with_prefix(prefix: &str, home: &str) -> Config {
        Config {
            prefix: PathBuf::from(prefix),
            cellar: PathBuf::from(format!("{prefix}/Cellar")),
            repository: PathBuf::from(prefix),
            library: PathBuf::from(format!("{prefix}/Library")),
            cache: PathBuf::from(format!("{home}/Library/Caches/Homebrew")),
            logs: PathBuf::from(format!("{home}/Library/Logs/Homebrew")),
            temp: PathBuf::from("/private/tmp"),
            home: PathBuf::from(home),
            api_domain: crate::config::DEFAULT_API_DOMAIN.to_string(),
            bottle_domain: crate::config::DEFAULT_BOTTLE_DOMAIN.to_string(),
            artifact_domain: None,
            github_packages_token: None,
            github_packages_user: None,
            no_auto_update: true,
            auto_update_secs: 86_400,
            api_auto_update_secs: 450,
            no_install_cleanup: true,
            no_install_upgrade: false,
            no_installed_dependents_check: false,
            no_emoji: false,
            install_badge: "🍺".to_string(),
            no_env_hints: true,
            verbose: false,
            debug: false,
            download_concurrency: 8,
            cleanup_max_age_days: 120,
            curl_retries: 3,
            cask_opts: vec![],
            brew_path: None,
            no_delegate: false,
            require_sandbox: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, status: ServiceStatus, user: Option<&str>, file: &str) -> ServiceInfo {
        ServiceInfo {
            name: name.to_string(),
            label: format!("sh.brew.{name}"),
            exit_code: match status {
                ServiceStatus::Error(c) => Some(c),
                _ => None,
            },
            loaded: !matches!(status, ServiceStatus::None),
            running: matches!(status, ServiceStatus::Started),
            status,
            user: user.map(str::to_string),
            file: PathBuf::from(file),
            pid: None,
            schedulable: false,
            registered: true,
            loaded_file: None,
            command: None,
            working_dir: None,
            root_dir: None,
            log_path: None,
            error_log_path: None,
            interval: None,
            cron: None,
        }
    }

    #[test]
    fn list_table_layout() {
        let services = vec![
            info(
                "foo",
                ServiceStatus::None,
                None,
                "/opt/homebrew/Cellar/foo/1.0/sh.brew.foo.plist",
            ),
            info(
                "postgresql@17",
                ServiceStatus::Started,
                Some("alice"),
                "/tmp/sandbox/home/Library/LaunchAgents/sh.brew.postgresql@17.plist",
            ),
            info("znc", ServiceStatus::Error(78), Some("root"), "/x.plist"),
        ];
        let table = format_list_table(&services);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        // `Name` is padded to the longest name, `Status` to 15 - 9 = 6.
        assert_eq!(lines[0], "Name          Status User  File");
        assert_eq!(lines[1], "foo           none                  ");
        assert!(
            lines[2].starts_with("postgresql@17 started         alice "),
            "{:?}",
            lines[2]
        );
        assert!(lines[2].ends_with("sh.brew.postgresql@17.plist"));
        assert_eq!(lines[3], "znc           error  78       root  /x.plist");
    }

    #[test]
    fn list_json_fields() {
        let services = vec![info(
            "foo",
            ServiceStatus::Error(3),
            Some("alice"),
            "/x.plist",
        )];
        let json: serde_json::Value = serde_json::from_str(&list_json(&services)).unwrap();
        assert_eq!(json[0]["name"], "foo");
        assert_eq!(json[0]["status"], "error");
        assert_eq!(json[0]["user"], "alice");
        assert_eq!(json[0]["file"], "/x.plist");
        assert_eq!(json[0]["exit_code"], 3);
        // Key order matches Homebrew's `JSON_FIELDS`.
        let text = list_json(&services);
        let order: Vec<usize> = ["name", "status", "user", "file", "exit_code"]
            .iter()
            .map(|k| text.find(&format!("\"{k}\"")).unwrap())
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{text}");
    }

    #[test]
    fn empty_table_is_empty() {
        assert_eq!(format_list_table(&[]), "");
        assert_eq!(list_json(&[]), "[]");
    }
}

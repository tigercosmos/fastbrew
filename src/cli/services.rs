//! `services` and its subcommands.
//!
//! Port of `cmd/services.rb` and `services/subcommand/*.rb`: the subcommand
//! names and aliases, `--all`, `--json`, `--sudo-service-user` and the error
//! wording of `Services::Cli`. The work itself is in `crate::services`.

use clap::Args;

use crate::error::{Error, Result};
use crate::output;
use crate::resolve;
use crate::services::{self, KegService, ServiceInfo};

use super::Ctx;

#[derive(Args, Debug)]
pub struct ServicesArgs {
    #[arg(value_name = "subcommand")]
    pub subcommand: Option<String>,
    #[arg(value_name = "formula")]
    pub names: Vec<String>,
    /// Operate on every managed service.
    #[arg(long)]
    pub all: bool,
    /// Output as JSON.
    #[arg(long)]
    pub json: bool,
    /// When run as root on macOS, run the service(s) as this user.
    // `cmd/services.rb` declares `flag "--sudo-service-user="`, so the value
    // is required: a bare `--sudo-service-user` is a usage error.
    #[arg(long, value_name = "user", require_equals = true)]
    pub sudo_service_user: Option<String>,
    /// Use the service file at this location (`start`, `run`, `restart`).
    #[arg(long, value_name = "path")]
    pub file: Option<String>,
    /// `stop`: leave the service registered to launch at login.
    #[arg(long)]
    pub keep: bool,
    /// `stop`: do not wait for the service to finish stopping.
    #[arg(long)]
    pub no_wait: bool,
    /// `stop`: wait at most this many seconds.
    #[arg(long, value_name = "seconds")]
    pub max_wait: Option<f64>,
}

/// `AbstractSubcommand` names with their aliases.
fn canonical(sub: &str) -> Option<&'static str> {
    const SUBCOMMANDS: &[(&str, &[&str])] = &[
        ("list", &["ls"]),
        ("info", &["i"]),
        ("start", &["launch", "load", "s", "l"]),
        ("stop", &["unload", "terminate", "term", "t", "u"]),
        ("restart", &["relaunch", "reload", "r"]),
        ("run", &[]),
        ("kill", &["k"]),
        ("cleanup", &["clean", "cl", "rm"]),
    ];
    SUBCOMMANDS
        .iter()
        .find(|(name, aliases)| *name == sub || aliases.contains(&sub))
        .map(|(name, _)| *name)
}

pub fn services(ctx: &Ctx, args: &ServicesArgs) -> Result<()> {
    // The default subcommand is `list`; a bare formula name is not one.
    let (sub, names): (&str, Vec<String>) = match args.subcommand.as_deref() {
        None => ("list", args.names.clone()),
        Some(raw) => match canonical(raw) {
            Some(name) => (name, args.names.clone()),
            None => {
                return Err(Error::user(format!(
                    "Invalid usage: unknown subcommand: `{raw}`"
                )));
            }
        },
    };
    // `Subcommand.dispatch`: the flag is only usable as root, and only on
    // macOS, where launchd has a system domain to put the service in.
    let sudo_user = match args.sudo_service_user.as_deref() {
        None => None,
        Some(user) if user.trim().is_empty() => {
            return Err(Error::user(
                "Invalid usage: `--sudo-service-user` requires a username.",
            ));
        }
        Some(user) => {
            if !services::launchd::is_root() {
                return Err(Error::user(
                    "Invalid usage: `--sudo-service-user` requires root privileges.",
                ));
            }
            Some(user)
        }
    };

    // Flags whose semantics fastbrew does not implement would change what the
    // command does, so they go to the Ruby `brew` rather than being ignored.
    for (set, flag) in [
        (args.file.is_some(), "--file"),
        (args.keep, "--keep"),
        (args.no_wait, "--no-wait"),
        (args.max_wait.is_some(), "--max-wait"),
    ] {
        if set {
            return ctx.delegate(&format!(
                "`services {sub} {flag}` is not implemented by fastbrew"
            ));
        }
    }

    // `Cli.take_root_ownership?` hands the files of the formula to root.
    if services::launchd::is_root() && matches!(sub, "start" | "restart") && sudo_user.is_none() {
        return ctx.delegate(&format!(
            "`services {sub}` as root is not implemented by fastbrew"
        ));
    }
    if args.all && !names.is_empty() {
        output::opoo("Ignoring the named formulae because `--all` is set.");
    }

    match sub {
        "list" => list(ctx, args),
        "info" => info(ctx, args, &names),
        "cleanup" => {
            let index = ctx.index()?;
            services::cleanup(&ctx.cfg, &|name| {
                resolve::resolve_formula(&ctx.cfg, index, name).ok()
            })
        }
        _ => act(ctx, args, sub, &names, sudo_user),
    }
}

fn list(ctx: &Ctx, args: &ServicesArgs) -> Result<()> {
    let list = services::list(&ctx.cfg)?;
    if list.is_empty() {
        // `ListSubcommand#run`: the hint only goes to a terminal.
        if output::stderr_is_tty() {
            output::opoo(&format!(
                "No services available to control with `{}`",
                services::BIN
            ));
        }
        if args.json {
            println!("[]");
        }
        return Ok(());
    }
    if args.json {
        println!("{}", services::list_json(&list));
    } else {
        print!("{}", services::format_list_table(&list));
    }
    Ok(())
}

fn info(ctx: &Ctx, args: &ServicesArgs, names: &[String]) -> Result<()> {
    let infos: Vec<ServiceInfo> = targets(ctx, args, "info", names)?
        .iter()
        .map(|service| service.info(&ctx.cfg))
        .collect();
    if infos.is_empty() {
        return Ok(());
    }
    if args.json {
        println!("{}", services::info_json(&infos));
        return Ok(());
    }
    for i in &infos {
        print!("{}", services::format_info(i, ctx.verbose));
    }
    Ok(())
}

/// `Cli.check!`: `--all` or at least one formula.
fn check(names: &[String]) -> Result<()> {
    if names.is_empty() {
        return Err(Error::user(
            "Invalid usage: Specify a formula name or use `--all`.",
        ));
    }
    Ok(())
}

/// `Services.targets`.
fn targets(ctx: &Ctx, args: &ServicesArgs, sub: &str, names: &[String]) -> Result<Vec<KegService>> {
    let index = ctx.index()?;
    if !args.all {
        check(names)?;
        // `Formulary.factory`: an unknown name fails here, and a formula that
        // is not installed does not.
        return names
            .iter()
            .map(|name| {
                let formula = resolve::resolve_formula(&ctx.cfg, index, name)?;
                Ok(services::formula_service(&ctx.cfg, &formula))
            })
            .collect();
    }
    // `start` only touches what is not loaded, `stop` only what is.
    let (loaded, skip_root) = match sub {
        "start" => (Some(false), !services::launchd::is_root()),
        "stop" => (Some(true), !services::launchd::is_root()),
        _ => (None, false),
    };
    Ok(services::available_services(&ctx.cfg, loaded, skip_root)
        .into_iter()
        .filter_map(
            |s| match resolve::resolve_formula(&ctx.cfg, index, &s.name) {
                Ok(formula) => Some(services::formula_service(&ctx.cfg, &formula)),
                Err(_) => services::read_keg_service(&ctx.cfg, &s.name),
            },
        )
        .collect())
}

fn act(
    ctx: &Ctx,
    args: &ServicesArgs,
    sub: &str,
    names: &[String],
    sudo_user: services::SudoUser<'_>,
) -> Result<()> {
    let targets = targets(ctx, args, sub, names)?;
    let mut cfg = ctx.cfg.clone();
    cfg.verbose |= ctx.verbose;
    let action = match sub {
        "start" => services::start,
        "stop" => services::stop,
        "restart" => return services::restart(&cfg, &targets, sudo_user),
        "run" => services::run,
        "kill" => services::kill,
        other => {
            return Err(Error::user(format!("Unknown subcommand: {other}")));
        }
    };
    for service in &targets {
        action(&cfg, service, sudo_user)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subcommand_aliases_match_homebrew() {
        assert_eq!(canonical("ls"), Some("list"));
        assert_eq!(canonical("list"), Some("list"));
        assert_eq!(canonical("i"), Some("info"));
        assert_eq!(canonical("launch"), Some("start"));
        assert_eq!(canonical("term"), Some("stop"));
        assert_eq!(canonical("reload"), Some("restart"));
        assert_eq!(canonical("k"), Some("kill"));
        assert_eq!(canonical("rm"), Some("cleanup"));
        assert_eq!(canonical("run"), Some("run"));
        assert_eq!(canonical("nope"), None);
    }
}

//! nerdfleet: the viewer, and the agent it starts on each host.

use nerdfleet::{add, agent, config, paths, resident_ctl, viewer};

const USAGE: &str = "\
nerdfleet - watch a fleet of machines from one terminal

USAGE
  nerdfleet                   open the overview of every host in the config
  nerdfleet add [ALIAS...]    add hosts from ~/.ssh/config to the config: the
                              ones named, or those you pick from a list
  nerdfleet config            print an example config file
  nerdfleet config --path     print where the config file lives
  nerdfleet check             check the config file and say what is wrong
  nerdfleet probe NAME        connect to one host and print what its agent
                              reports, without the dashboard
  nerdfleet resident enable NAME
                              keep an agent running on NAME as a user
                              service: 24 hours of history, and alerts
  nerdfleet resident disable NAME [--purge]
                              stop and remove it (--purge: its saved history
                              and alerts too)
  nerdfleet resident status NAME
  nerdfleet resident test-alert NAME
                              send a test alert through NAME's alert hook,
                              ~/.config/nerdfleet/on-alert there

OPTIONS
  -c, --config PATH           use PATH instead of ~/.config/nerdfleet/config.toml
                              (also honored via $NERDFLEET_CONFIG)
  -h, --help                  this text
  -V, --version               version

Hosts are aliases from ~/.ssh/config: nerdfleet connects with your own SSH
setup and copies its agent to ~/.cache/nerdfleet on each host. Nothing runs
there after you quit, unless you make it resident.";

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (config_override, rest) = match raw.as_slice() {
        [flag] if flag == "--config" || flag == "-c" => {
            eprintln!("nerdfleet: {flag} requires a path\nTry `nerdfleet --help`.");
            std::process::exit(2);
        }
        [flag, path, rest @ ..] if flag == "--config" || flag == "-c" => (Some(std::path::PathBuf::from(path)), rest),
        [flag, rest @ ..] if flag.starts_with("--config=") => {
            let path = &flag["--config=".len()..];
            if path.is_empty() {
                eprintln!("nerdfleet: --config requires a path\nTry `nerdfleet --help`.");
                std::process::exit(2);
            }
            (Some(std::path::PathBuf::from(path)), rest)
        }
        [flag, rest @ ..] if flag.starts_with("-c=") => {
            let path = &flag["-c=".len()..];
            if path.is_empty() {
                eprintln!("nerdfleet: -c requires a path\nTry `nerdfleet --help`.");
                std::process::exit(2);
            }
            (Some(std::path::PathBuf::from(path)), rest)
        }
        _ => (None, raw.as_slice()),
    };
    let config_path = config_override.unwrap_or_else(paths::config_path);
    let args: Vec<&str> = rest.iter().map(String::as_str).collect();
    let result = match args[..] {
        [] => viewer::run(&config_path),
        // Started by the viewer on each host.
        ["agent", "--stdio"] => agent::run_stdio(),
        // Started by systemd on hosts with a resident agent.
        ["agent", "--resident"] => agent::run_resident(),
        // Started by the viewer on a Slurm cluster's login node.
        ["agent", "--relay", name, hash] => agent::run_relay(name, hash),
        // Started by systemd when the resident agent has alerts for the hook.
        ["agent", "--notify"] => agent::run_notify(),
        // Run over SSH by `nerdfleet resident test-alert`.
        ["agent", "--test-alert"] => agent::test_alert(),
        ["resident", _, name, ..] if is_cluster(&config_path, name) => Err(anyhow::anyhow!(
            "{name} is a Slurm cluster: its login node is shared, and nerdfleet keeps no resident agent there"
        )),
        ["resident", "enable", name] => with_host(&config_path, name, resident_ctl::enable),
        ["resident", "disable", name] => with_host(&config_path, name, |h, dir| resident_ctl::disable(h, dir, false)),
        ["resident", "disable", name, "--purge"] => {
            with_host(&config_path, name, |h, dir| resident_ctl::disable(h, dir, true))
        }
        ["resident", "status", name] => with_host(&config_path, name, resident_ctl::status),
        ["resident", "test-alert", name] => with_host(&config_path, name, resident_ctl::test_alert),
        ["add", ref aliases @ ..] => add::run(aliases, &config_path, &paths::ssh_config_path(), &paths::home()),
        ["config"] => {
            print!("{}", config::TEMPLATE);
            Ok(())
        }
        ["config", "--path"] => {
            println!("{}", config_path.display());
            Ok(())
        }
        ["check"] => check(&config_path),
        ["probe", name] => viewer::probe(&config_path, name),
        ["-h" | "--help"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["-V" | "--version"] => {
            println!("nerdfleet {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("nerdfleet: unknown arguments\nTry `nerdfleet --help`.");
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("nerdfleet: {e:#}");
        std::process::exit(1);
    }
}

/// Whether the config names `name` as a Slurm cluster.
fn is_cluster(path: &std::path::Path, name: &str) -> bool {
    config::Config::load(path).is_ok_and(|c| c.hosts.iter().any(|h| h.name == name && h.slurm))
}

/// Runs `f` for the host called `name` in the config.
fn with_host(
    path: &std::path::Path,
    name: &str,
    f: impl FnOnce(&config::Host, &std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let c = config::Config::load(path)?;
    let Some(host) = c.hosts.iter().find(|h| h.name == name) else {
        anyhow::bail!("no host named {name:?} in {}", path.display());
    };
    let control_dir = paths::private_dir(&paths::runtime_dir().join("ssh"))?;
    let result = f(host, &control_dir);
    if let config::Access::Ssh(alias) = &host.access {
        if let Ok(ssh) = nerdfleet::remote::Ssh::new(alias, &control_dir) {
            ssh.close();
        }
    }
    result
}

fn check(path: &std::path::Path) -> anyhow::Result<()> {
    let theme = nerdmux::embed::theme_path();
    if theme.exists() {
        let problems = nerdmux::embed::check_theme();
        println!("{}: {}", theme.display(), if problems.is_empty() { "fine" } else { "used, except" });
        for p in problems {
            println!("  {p}");
        }
    }
    let c = config::Config::load(path)?;
    if !path.exists() {
        println!(
            "{} does not exist yet: the fleet is empty. `nerdfleet add` picks hosts from ~/.ssh/config.",
            path.display()
        );
        return Ok(());
    }
    println!("{}: {} host(s), sampling every {} ms", path.display(), c.hosts.len(), c.interval_ms);
    for h in &c.hosts {
        match &h.access {
            config::Access::Ssh(alias) => println!("  {:<16} ssh {alias}", h.name),
            config::Access::Local => println!("  {:<16} this machine", h.name),
        }
    }
    Ok(())
}

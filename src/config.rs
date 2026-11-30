//! The fleet: `~/.config/nerdfleet/config.toml`.
//!
//! The config names hosts and nothing about how to reach them: each host is
//! an alias from the user's `~/.ssh/config`, which already holds the
//! address, user, key and jump hosts. There is no place here for a
//! password, token or key, and nothing ships with a default host.

use serde::Deserialize;
use std::path::Path;

pub const TEMPLATE: &str = r#"# nerdfleet: the machines to watch.
#
# Each host is an alias from ~/.ssh/config. Put the address, user, key and
# any jump host there, not here: this file holds no secrets and has no
# place for one.

# [[host]]
# name = "gpu-box"      # the label shown in nerdfleet
# ssh = "gpu-box"       # a Host alias from ~/.ssh/config, or user@host

# A Slurm cluster, by its login node: your jobs, and live stats from the
# nodes they run on.
# [[host]]
# name = "cluster"
# ssh = "login-node"
# slurm = true

# The machine nerdfleet runs on, without SSH.
# [[host]]
# name = "laptop"
# local = true

# [sampling]
# interval_ms = 1000    # how often agents measure, 250 to 60000

# [alerts]
# stall_s = 600         # seconds of idle GPUs before a training stall alert (30 to 86400)
# disk_full_pct = 90    # disk usage percent before a disk-full alert (50 to 99)
# gpu_mem_full_pct = 95 # GPU memory percent before a memory-full alert (50 to 99)
# gpu_mem_s = 120       # seconds GPU memory must stay full (10 to 3600)
# throttle_s = 300      # seconds a GPU must stay throttled (10 to 3600)
"#;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub hosts: Vec<Host>,
    pub interval_ms: u32,
    pub alerts: crate::model::AlertThresholds,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub name: String,
    pub access: Access,
    /// A Slurm cluster's login node: the agent there relays for agents on
    /// the nodes of the user's jobs.
    pub slurm: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Access {
    /// Over SSH, by an alias the user's SSH config knows.
    Ssh(String),
    /// This machine: the agent runs as a child process.
    Local,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    host: Vec<RawHost>,
    #[serde(default)]
    sampling: RawSampling,
    #[serde(default)]
    alerts: RawAlerts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHost {
    name: String,
    ssh: Option<String>,
    #[serde(default)]
    local: bool,
    #[serde(default)]
    slurm: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawSampling {
    interval_ms: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawAlerts {
    stall_s: Option<u32>,
    disk_full_pct: Option<u8>,
    gpu_mem_full_pct: Option<u8>,
    gpu_mem_s: Option<u32>,
    throttle_s: Option<u32>,
}

impl Config {
    /// Reads the config at `path`, after checking that nobody else could
    /// have written it. A missing file is an empty fleet.
    pub fn load(path: &Path) -> anyhow::Result<Config> {
        if !path.exists() {
            return Ok(Config { hosts: Vec::new(), interval_ms: 1000, alerts: Default::default() });
        }
        crate::paths::check_owned(path)?;
        let text = std::fs::read_to_string(path)?;
        Config::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Config> {
        let raw: Raw = toml_edit::de::from_str(text)?;
        let mut hosts: Vec<Host> = Vec::new();
        for h in raw.host {
            check_name(&h.name)?;
            if hosts.iter().any(|o| o.name == h.name) {
                anyhow::bail!("host {:?} is listed twice", h.name);
            }
            let access = match (h.ssh, h.local) {
                (Some(_), true) => anyhow::bail!("host {:?}: use either ssh or local, not both", h.name),
                (None, false) => anyhow::bail!("host {:?}: needs ssh = \"<alias>\" or local = true", h.name),
                (None, true) => Access::Local,
                (Some(alias), false) => {
                    check_alias(&alias).map_err(|e| anyhow::anyhow!("host {:?}: {e}", h.name))?;
                    Access::Ssh(alias)
                }
            };
            if h.slurm && access == Access::Local {
                anyhow::bail!("host {:?}: slurm = true needs ssh = \"<login node alias>\"", h.name);
            }
            hosts.push(Host { name: h.name, access, slurm: h.slurm });
        }
        let interval_ms = raw.sampling.interval_ms.unwrap_or(1000);
        if !(crate::model::MIN_INTERVAL_MS..=crate::model::MAX_INTERVAL_MS).contains(&interval_ms) {
            anyhow::bail!("sampling.interval_ms must be between 250 and 60000");
        }
        let alerts = parse_alerts(raw.alerts)?;
        Ok(Config { hosts, interval_ms, alerts })
    }
}

fn parse_alerts(raw: RawAlerts) -> anyhow::Result<crate::model::AlertThresholds> {
    let mut t = crate::model::AlertThresholds::default();
    if let Some(v) = raw.stall_s {
        if !(30..=86_400).contains(&v) {
            anyhow::bail!("alerts.stall_s must be between 30 and 86400");
        }
        t.stall_s = v;
    }
    if let Some(v) = raw.disk_full_pct {
        if !(50..=99).contains(&v) {
            anyhow::bail!("alerts.disk_full_pct must be between 50 and 99");
        }
        t.disk_full_pct = v;
    }
    if let Some(v) = raw.gpu_mem_full_pct {
        if !(50..=99).contains(&v) {
            anyhow::bail!("alerts.gpu_mem_full_pct must be between 50 and 99");
        }
        t.gpu_mem_full_pct = v;
    }
    if let Some(v) = raw.gpu_mem_s {
        if !(10..=3_600).contains(&v) {
            anyhow::bail!("alerts.gpu_mem_s must be between 10 and 3600");
        }
        t.gpu_mem_s = v;
    }
    if let Some(v) = raw.throttle_s {
        if !(10..=3_600).contains(&v) {
            anyhow::bail!("alerts.throttle_s must be between 10 and 3600");
        }
        t.throttle_s = v;
    }
    Ok(t)
}

fn check_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        anyhow::bail!("host name {name:?} must be 1 to 64 printable characters");
    }
    Ok(())
}

/// An SSH destination as a plain alias or `user@alias`. Anything else is
/// refused, so a config value can never become an option to `ssh` (a
/// leading `-`) or reach a shell.
pub fn check_alias(alias: &str) -> anyhow::Result<()> {
    let ok_part = |p: &str| {
        !p.is_empty() && !p.starts_with('-') && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    let valid = match alias.split_once('@') {
        Some((user, host)) => ok_part(user) && ok_part(host),
        None => ok_part(alias),
    };
    if !valid || alias.len() > 255 {
        anyhow::bail!(
            "ssh = {alias:?} must be an alias from ~/.ssh/config or user@host, using letters, digits, '.', '_' and '-'"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_is_a_valid_empty_fleet() {
        let c = Config::parse(TEMPLATE).unwrap();
        assert!(c.hosts.is_empty());
        assert_eq!(c.interval_ms, 1000);
    }

    #[test]
    fn hosts_are_read() {
        let c = Config::parse(
            "[[host]]\nname = \"a\"\nssh = \"a\"\n[[host]]\nname = \"me\"\nlocal = true\n[sampling]\ninterval_ms = 500\n",
        )
        .unwrap();
        assert_eq!(c.hosts[0].access, Access::Ssh("a".into()));
        assert_eq!(c.hosts[1].access, Access::Local);
        assert!(!c.hosts[0].slurm);
        assert_eq!(c.interval_ms, 500);
        let c = Config::parse("[[host]]\nname = \"c\"\nssh = \"login\"\nslurm = true\n").unwrap();
        assert!(c.hosts[0].slurm);
    }

    #[test]
    fn aliases_that_could_become_options_or_commands_are_refused() {
        for bad in ["-oProxyCommand=sh", "a b", "a;b", "host`id`", "$(id)", "a@-b", "@a", "a@", "", "a/b", "a\nb"] {
            assert!(check_alias(bad).is_err(), "{bad:?} was accepted");
        }
        for good in ["gpu-box", "gpu-box.lan", "user@login-node", "node_01"] {
            assert!(check_alias(good).is_ok(), "{good:?} was refused");
        }
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(Config::parse("[[host]]\nname = \"a\"\n").is_err());
        assert!(Config::parse("[[host]]\nname = \"a\"\nssh = \"a\"\nlocal = true\n").is_err());
        assert!(Config::parse("[[host]]\nname = \"a\"\nssh = \"a\"\n[[host]]\nname = \"a\"\nssh = \"b\"\n").is_err());
        assert!(Config::parse("[[host]]\nname = \"a\"\nssh = \"a\"\npassword = \"x\"\n").is_err());
        assert!(Config::parse("[sampling]\ninterval_ms = 10\n").is_err());
        assert!(Config::parse("[[host]]\nname = \"a\"\nlocal = true\nslurm = true\n").is_err());
        assert!(Config::parse("[alerts]\ndisk_full_pct = 100\n").is_err());
        assert!(Config::parse("[alerts]\nstall_s = 5\n").is_err());
    }

    #[test]
    fn alert_thresholds_are_read() {
        let c = Config::parse(
            "[alerts]\nstall_s = 300\ndisk_full_pct = 85\ngpu_mem_full_pct = 90\ngpu_mem_s = 60\nthrottle_s = 120\n",
        )
        .unwrap();
        assert_eq!(c.alerts.stall_s, 300);
        assert_eq!(c.alerts.disk_full_pct, 85);
        assert_eq!(c.alerts.gpu_mem_full_pct, 90);
        assert_eq!(c.alerts.gpu_mem_s, 60);
        assert_eq!(c.alerts.throttle_s, 120);
    }
}

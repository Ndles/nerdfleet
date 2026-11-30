//! CLI integration tests for config selection (`-c`/`--config`/`NERDFLEET_CONFIG`),
//! `check`, and `probe` against the local machine.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nerdfleet-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_nerdfleet"))
}

#[test]
fn config_path_honors_flags_and_env() {
    let dir = scratch("path");
    let cfg = dir.join("work.toml");

    // -c PATH
    let out = bin().args(["-c", cfg.to_str().unwrap(), "config", "--path"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), cfg.to_str().unwrap());

    // --config=PATH
    let out = bin().args([&format!("--config={}", cfg.display()), "config", "--path"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), cfg.to_str().unwrap());

    // NERDFLEET_CONFIG env var
    let out = bin().args(["config", "--path"]).env("NERDFLEET_CONFIG", &cfg).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), cfg.to_str().unwrap());

    // Missing path after --config is exit 2
    let out = bin().args(["--config"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_validates_alerts_and_probe_reaches_local_host() {
    let dir = scratch("check-probe");
    let cfg = dir.join("fleet.toml");
    let run = dir.join("run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();

    // Invalid alerts threshold fails `check`.
    std::fs::write(&cfg, "[[host]]\nname = \"me\"\nlocal = true\n[alerts]\ndisk_full_pct = 10\n").unwrap();
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let bad = bin().args(["-c", cfg.to_str().unwrap(), "check"]).output().unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("alerts.disk_full_pct"));

    // Valid config with custom [alerts] passes `check` and `probe me`.
    std::fs::write(&cfg, "[[host]]\nname = \"me\"\nlocal = true\n[alerts]\nstall_s = 300\ndisk_full_pct = 85\n")
        .unwrap();
    let ok = bin().args(["-c", cfg.to_str().unwrap(), "check"]).output().unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("1 host(s)"));

    #[cfg(target_os = "linux")]
    {
        let probe =
            bin().args(["-c", cfg.to_str().unwrap(), "probe", "me"]).env("XDG_RUNTIME_DIR", &run).output().unwrap();
        assert!(probe.status.success(), "{}", String::from_utf8_lossy(&probe.stderr));
        let stdout = String::from_utf8_lossy(&probe.stdout);
        assert!(stdout.contains("CPU") || stdout.contains("cpu") || !stdout.trim().is_empty(), "{stdout}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

# Changelog

All notable changes to `nerdfleet` are documented in this file.

## [0.2.7] - 2026-11-30

### Added
- Slurm cluster support: login-node relay watching `squeue` jobs and per-node agents via `srun --overlap`.
- Configurable alert thresholds via `[alerts]` in `config.toml` (`stall_s`, `disk_full_pct`, `gpu_mem_full_pct`, `gpu_mem_s`, `throttle_s`), propagated to watch-mode, resident, and Slurm node agents (protocol v8).
- `-c` / `--config PATH` CLI option and `NERDFLEET_CONFIG` environment variable for switching between fleet configs.
- Automated `cargo-audit` security advisory check in CI.

### Changed
- SSH `ControlMaster` connections are now closed in parallel on quit for faster shutdown across multi-host fleets.

## [0.2.6]

### Added
- Resident agent alert hook (`~/.config/nerdfleet/on-alert`) executed by a privilege-separated systemd user service (`nerdfleet-notify`), plus `nerdfleet resident test-alert`.

## [0.2.5]

### Changed
- Release carrying the `nerdtui` → `nerdscope` rename (fixing `cargo fmt` that blocked `0.2.4`).

## [0.2.4]

### Changed
- Updated run viewer integration from `nerdtui` to `nerdscope`.

## [0.2.3]

### Added
- Training run and queue tracking from run cards (`docs/runcards.md`), with loss curves, ETAs, and run alerts.

## [0.2.2]

### Changed
- Upgraded to `ratatui` 0.30 and `crossterm` 0.29 (dropping the unsound `lru` transitive dependency).

## [0.2.1]

### Added
- Interactive `nerdfleet add` from `~/.ssh/config`, in-place resident agent updates (`u`), and mouse support.

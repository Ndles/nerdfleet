//! A cluster's relay against fake Slurm commands: `squeue` and `sacct`
//! print what the test wrote, and `srun` runs its command right here, so
//! the "nodes" are agents on this machine.
//!
//! `in_docker` runs the same against a real Slurm in Docker; see there.
#![cfg(target_os = "linux")]

use nerdfleet::model::{AgentMsg, AlertKind, AlertThresholds, Frame, ViewerMsg};
use nerdfleet::proto::{read_frame, write_frame};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn the_relay_follows_jobs_onto_their_nodes() {
    let home = std::env::temp_dir().join(format!("nerdfleet-slurm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let (bin, fake, run) = (home.join("bin"), home.join("fake"), home.join("run"));
    for d in [&bin, &fake, &run] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();

    // The agent where clusters keep it: the home directory, shared with the nodes.
    let agents = home.join(".cache/nerdfleet");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::set_permissions(&agents, std::fs::Permissions::from_mode(0o700)).unwrap();
    let exe = std::fs::read(env!("CARGO_BIN_EXE_nerdfleet")).unwrap();
    let hash: String = Sha256::digest(&exe).iter().map(|b| format!("{b:02x}")).collect();
    let name = "agent-test-x86_64-linux";
    std::fs::write(agents.join(name), &exe).unwrap();
    std::fs::set_permissions(agents.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();

    let queue = fake.join("queue");
    std::fs::write(&queue, "4242|RUNNING|gpu|2|1:00:00|4:00:00|gres/gpu:4|gpu-node-[01-02]|train-llm\n").unwrap();
    std::fs::write(fake.join("sacct"), "FAILED|1:0|01:00:00\n").unwrap();
    write_exe(&bin.join("squeue"), &format!("#!/bin/sh\ncat '{}'\n", queue.display()));
    write_exe(&bin.join("sacct"), &format!("#!/bin/sh\ncat '{}'\n", fake.join("sacct").display()));
    // Runs the command after srun's own options, here.
    write_exe(&bin.join("srun"), "#!/bin/sh\nwhile [ \"$1\" != /bin/sh ]; do shift; done\nexec \"$@\"\n");

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let mut relay = Command::new(agents.join(name))
        .args(["agent", "--relay", name, &hash])
        .env("HOME", &home)
        .env("PATH", path)
        .env("XDG_RUNTIME_DIR", &run)
        .env_remove("XDG_CACHE_HOME")
        .env("NERDFLEET_SLURM_POLL_MS", "1000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = relay.stdin.take().unwrap();
    let mut out = relay.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(Some(f)) = read_frame::<_, Frame<AgentMsg>>(&mut out) {
            if tx.send(f).is_err() {
                break;
            }
        }
    });
    let next = || rx.recv_timeout(Duration::from_secs(20)).expect("the relay went quiet");
    write_frame(&mut stdin, &Frame { route: vec![], msg: ViewerMsg::Subscribe { interval_ms: 500, detail: false } })
        .unwrap();
    write_frame(
        &mut stdin,
        &Frame {
            route: vec![],
            msg: ViewerMsg::Configure(AlertThresholds { disk_full_pct: 85, stall_s: 180, ..Default::default() }),
        },
    )
    .unwrap();

    let mut jobs = None;
    let mut nodes = Vec::new();
    let mut node_samples = std::collections::HashMap::new();
    let mut detailed = false;
    let mut asked_detail = false;
    // Both nodes report, and the one asked for detail sends it.
    while jobs.is_none() || node_samples.len() < 2 || !node_samples.values().all(|n| *n >= 2) || !detailed {
        let f = next();
        match (&f.route[..], f.msg) {
            ([], AgentMsg::Jobs(j)) => jobs = Some(j),
            ([], AgentMsg::Node(n)) => nodes.push(n),
            ([], AgentMsg::Error(e)) => panic!("relay: {e}"),
            ([slot], AgentMsg::Sample(_)) => *node_samples.entry(*slot).or_insert(0) += 1,
            ([slot], AgentMsg::Workloads(w)) if *slot == nodes[0].slot && !w.top.is_empty() => detailed = true,
            _ => {}
        }
        if !asked_detail && !nodes.is_empty() {
            asked_detail = true;
            let msg = ViewerMsg::Subscribe { interval_ms: 500, detail: true };
            write_frame(&mut stdin, &Frame { route: vec![nodes[0].slot], msg }).unwrap();
        }
    }
    let jobs = jobs.unwrap();
    assert_eq!(jobs[0].nodes, ["gpu-node-01", "gpu-node-02"]);
    let mut on: Vec<&str> = nodes.iter().map(|n| n.node.as_str()).collect();
    on.sort();
    assert_eq!(on, ["gpu-node-01", "gpu-node-02"]);

    // The job ends: its node agents go, and sacct says how.
    std::fs::write(&queue, "").unwrap();
    let mut gone = 0;
    let mut alert = None;
    while gone < 2 || alert.is_none() {
        let f = next();
        match (&f.route[..], f.msg) {
            ([], AgentMsg::NodeGone(_)) => gone += 1,
            ([], AgentMsg::Alerts(a)) => alert = a.into_iter().next(),
            _ => {}
        }
    }
    let alert = alert.unwrap();
    assert_eq!(alert.kind, AlertKind::JobEnded);
    assert_eq!(alert.message, "job 4242 train-llm failed with exit code 1 after 1h 0m");

    drop(stdin);
    assert!(relay.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&home);
}

/// The relay on a real Slurm: the controller container of
/// giovtorres/slurm-docker-cluster as the login node, its two CPU workers
/// as the nodes, `/data` (shared by all) as the home directory. Needs the
/// cluster running (on a machine with an NVIDIA GPU, with `AutoDetect=off`
/// in its `/etc/slurm/gres.conf`, or the CPU nodes come up invalid) and an
/// agent built for glibc 2.28:
///
/// ```sh
/// cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.28
/// NERDFLEET_SLURM_DOCKER=target/x86_64-unknown-linux-gnu/release/nerdfleet \
///     cargo test --test slurm in_docker -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn in_docker() {
    let Some(agent) = std::env::var_os("NERDFLEET_SLURM_DOCKER") else {
        panic!("NERDFLEET_SLURM_DOCKER names the agent to use")
    };
    let docker = |args: &[&str]| {
        let out = Command::new("docker").args(args).output().unwrap();
        assert!(out.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let exe = std::fs::read(&agent).unwrap();
    let hash: String = Sha256::digest(&exe).iter().map(|b| format!("{b:02x}")).collect();
    let name = format!("agent-it-x86_64-linux-{}", &hash[..12]);
    let home = "/data/nerdfleet-home";
    let dir = format!("{home}/.cache/nerdfleet");
    docker(&["exec", "slurmctld", "sh", "-c", &format!("mkdir -p {dir} && chmod 700 {home} {home}/.cache {dir}")]);
    docker(&["cp", &agent.to_string_lossy(), &format!("slurmctld:{dir}/{name}")]);
    docker(&["exec", "slurmctld", "chmod", "700", &format!("{dir}/{name}")]);
    let job = docker(&["exec", "slurmctld", "sbatch", "--parsable", "-N2", "-J", "nf-it", "--wrap", "srun sleep 600"]);
    // Running on both nodes before the relay looks.
    for _ in 0..60 {
        if docker(&["exec", "slurmctld", "squeue", "-h", "-j", &job, "-o", "%T"]) == "RUNNING" {
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let mut relay = Command::new("docker")
        .args(["exec", "-i", "-e", &format!("HOME={home}"), "-e", "NERDFLEET_SLURM_POLL_MS=2000", "slurmctld"])
        .arg(format!("{dir}/{name}"))
        .args(["agent", "--relay", &name, &hash])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut stdin = relay.stdin.take().unwrap();
    let mut out = relay.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(Some(f)) = read_frame::<_, Frame<AgentMsg>>(&mut out) {
            if tx.send(f).is_err() {
                break;
            }
        }
    });
    let next = || rx.recv_timeout(Duration::from_secs(60)).expect("the relay went quiet");
    write_frame(&mut stdin, &Frame { route: vec![], msg: ViewerMsg::Subscribe { interval_ms: 1000, detail: false } })
        .unwrap();

    let mut nodes = Vec::new();
    let mut hostnames = std::collections::HashMap::new();
    let mut samples = std::collections::HashMap::new();
    while hostnames.len() < 2 || samples.values().filter(|n| **n >= 2).count() < 2 {
        let f = next();
        match (&f.route[..], f.msg) {
            ([], AgentMsg::Jobs(j)) => {
                println!("jobs: {:?}", j.iter().map(|j| (&j.id, &j.state, &j.nodes)).collect::<Vec<_>>())
            }
            ([], AgentMsg::Node(n)) => {
                println!("node agent {} on {} for job {}", n.slot, n.node, n.job);
                nodes.push(n)
            }
            ([], AgentMsg::Error(e)) => panic!("relay: {e}"),
            ([slot], AgentMsg::Inventory(i)) => {
                println!("slot {slot}: {} · {} threads", i.hostname, i.threads);
                hostnames.insert(*slot, i.hostname);
            }
            ([slot], AgentMsg::Sample(_)) => *samples.entry(*slot).or_insert(0) += 1,
            ([slot], AgentMsg::Error(e)) => println!("slot {slot}: {e}"),
            _ => {}
        }
    }
    let mut seen: Vec<String> = hostnames.values().cloned().collect();
    seen.sort();
    assert_eq!(seen, ["c1", "c2"], "one agent on each node, inside the job");

    docker(&["exec", "slurmctld", "scancel", &job]);
    let mut gone = 0;
    let mut alert = None;
    while gone < 2 || alert.is_none() {
        let f = next();
        match (&f.route[..], f.msg) {
            ([], AgentMsg::NodeGone(_)) => gone += 1,
            ([], AgentMsg::Alerts(a)) => alert = a.into_iter().find(|a| a.kind == AlertKind::JobEnded),
            _ => {}
        }
    }
    let alert = alert.unwrap();
    println!("alert: {}", alert.message);
    assert!(alert.message.starts_with(&format!("job {job} nf-it was cancelled after")), "{}", alert.message);
    drop(stdin);
    assert!(relay.wait().unwrap().success());
}

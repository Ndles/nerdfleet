//! The agent on a Slurm cluster's login node (`agent --relay NAME HASH`):
//! it watches the user's jobs, and starts an agent on each node they run
//! on, inside the job, with `srun --overlap`.
//!
//! Each node agent is the same file as this one, checked against the same
//! hash before it runs; on clusters the home directory, where agents live,
//! is shared with the nodes. Its frames reach the viewer with a route of
//! one hop, the node's slot, and the viewer's frames with that route go
//! back to it. `srun` and not SSH: many clusters refuse SSH to a node where
//! the user has no job (pam_slurm_adopt), and a step of the job runs in the
//! job's own share of the node, so the agent sees the job's GPUs.
//!
//! The queue is read every `POLL`, never faster: the controller is shared
//! by everyone on the cluster.

use super::alerts::Engine;
use super::runs::Note;
use super::slurm;
use crate::model::{AgentMsg, AlertKind, AlertThresholds, Frame, Job, NodeInfo, ViewerMsg};
use crate::proto::{read_frame, write_frame};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the queue is read.
const POLL: Duration = Duration::from_secs(10);

/// `POLL`, or `NERDFLEET_SLURM_POLL_MS` for tests, never under a second.
fn poll() -> Duration {
    std::env::var("NERDFLEET_SLURM_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(POLL, |ms: u64| Duration::from_millis(ms.max(1000)))
}
/// Node agents at once, whatever the jobs: the first nodes of each job.
pub const MAX_NODES: usize = crate::model::RELAY_MAX_NODES;
/// A node agent that ended while its job runs is started again after this,
/// and given up on after `MAX_FAILS` tries in a row.
const RESTART: Duration = Duration::from_secs(30);
const MAX_FAILS: u32 = 3;
/// A node agent that has said nothing this long is not going to: srun is
/// waiting for a step the job has no room for, or the node is gone.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// The nodes to have agents on: of running jobs, oldest job first, at most
/// `max` in all, and each job's first nodes before the next job's rest.
pub fn wanted(jobs: &[Job], max: usize) -> Vec<(String, String)> {
    let running: Vec<&Job> = jobs.iter().filter(|j| j.running() && !j.nodes.is_empty()).collect();
    let mut out = Vec::new();
    let mut round = 0;
    // A round takes one more node of every job, so one big job does not
    // crowd out the rest.
    while out.len() < max {
        let mut took = false;
        for j in &running {
            if let Some(n) = j.nodes.get(round) {
                if out.len() < max {
                    out.push((j.id.clone(), n.clone()));
                    took = true;
                }
            }
        }
        if !took {
            break;
        }
        round += 1;
    }
    out
}

/// The command that starts an agent on `node` of job `job`, checked
/// against `hash` there before it runs.
pub fn srun(job: &str, node: &str, name: &str, hash: &str) -> Command {
    let script = format!("{}{}", crate::remote::PREPARE, crate::remote::RUN_SCRIPT);
    let mut cmd = Command::new("srun");
    cmd.arg(format!("--jobid={job}"))
        .arg(format!("--nodelist={node}"))
        .args(["--overlap", "--nodes=1", "--ntasks=1", "--unbuffered", "--quiet", "--kill-on-bad-exit=0"])
        .args(["--job-name=nerdfleet", "/bin/sh", "-c", &script, "nerdfleet", name, hash]);
    cmd
}

type Out = Arc<Mutex<std::io::BufWriter<std::io::Stdout>>>;

fn send(out: &Out, route: Vec<u16>, msg: AgentMsg) -> std::io::Result<()> {
    let mut w = out.lock().unwrap();
    write_frame(&mut *w, &Frame { route, msg })?;
    w.flush()
}

/// What the threads tell the main loop.
enum Ev {
    Viewer(Frame<ViewerMsg>),
    ViewerGone,
    /// A node agent ended, with the end of what it wrote to stderr.
    NodeEnded(u16, String),
}

struct Node {
    info: NodeInfo,
    child: Child,
    stdin: Option<ChildStdin>,
}

struct Restart {
    after: Instant,
    fails: u32,
}

pub fn run(name: &str, hash: &str) -> anyhow::Result<()> {
    let out: Out = Arc::new(Mutex::new(std::io::BufWriter::new(std::io::stdout())));
    send(&out, vec![], AgentMsg::Hello(super::hello(false)))?;
    // The login node itself, by name only: its load is everyone's, not news.
    let inventory = crate::model::Inventory {
        hostname: super::linux::hostname(),
        os: super::linux::os_name(),
        kernel: super::linux::kernel(),
        ..Default::default()
    };
    send(&out, vec![], AgentMsg::Inventory(inventory))?;

    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            while let Ok(Some(f)) = read_frame::<_, Frame<ViewerMsg>>(&mut stdin) {
                if tx.send(Ev::Viewer(f)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Ev::ViewerGone);
        });
    }
    relay(name, hash, &out, &tx, &rx)
}

fn relay(name: &str, hash: &str, out: &Out, tx: &Sender<Ev>, rx: &Receiver<Ev>) -> anyhow::Result<()> {
    let mut nodes: HashMap<u16, Node> = HashMap::new();
    let mut restarts: HashMap<(String, String), Restart> = HashMap::new();
    let mut next_slot: u16 = 1;
    let mut jobs: Vec<Job> = Vec::new();
    let mut seen: Option<HashSet<String>> = None;
    let mut engine = Engine::default();
    let mut said: HashSet<String> = HashSet::new();
    let mut interval_ms = 1000;
    let mut thresholds = AlertThresholds::default();
    let mut polled: Option<Instant> = None;
    let every = poll();

    let result = loop {
        // The queue, every POLL.
        if polled.is_none_or(|t| t.elapsed() >= every) {
            polled = Some(Instant::now());
            match slurm::jobs() {
                Ok(now) => {
                    let ids: HashSet<String> = now.iter().map(|j| j.id.clone()).collect();
                    // Jobs gone since the last look have ended; the first
                    // look has nothing to compare with.
                    let mut notes = Vec::new();
                    if let Some(before) = &seen {
                        for gone in jobs.iter().filter(|j| before.contains(&j.id) && !ids.contains(&j.id)) {
                            notes.push(end_note(gone));
                        }
                    }
                    seen = Some(ids);
                    jobs = now;
                    if send(out, vec![], AgentMsg::Jobs(jobs.clone())).is_err() {
                        break Ok(());
                    }
                    if !notes.is_empty() {
                        let alerts = engine.runs(super::core::now_ms(), notes);
                        if send(out, vec![], AgentMsg::Alerts(alerts)).is_err() {
                            break Ok(());
                        }
                    }
                }
                Err(e) => {
                    let e = e.to_string();
                    if said.insert(e.clone()) && send(out, vec![], AgentMsg::Error(e)).is_err() {
                        break Ok(());
                    }
                }
            }
            // Agents for the nodes wanted, none for the rest.
            let want = wanted(&jobs, MAX_NODES);
            let stale: Vec<u16> = nodes
                .iter()
                .filter(|(_, n)| !want.contains(&(n.info.job.clone(), n.info.node.clone())))
                .map(|(s, _)| *s)
                .collect();
            for slot in stale {
                if let Some(n) = nodes.remove(&slot) {
                    stop(n);
                    if send(out, vec![], AgentMsg::NodeGone(slot)).is_err() {
                        break;
                    }
                }
            }
            restarts.retain(|k, _| want.contains(k));
            for (job, node) in want {
                let key = (job.clone(), node.clone());
                if nodes.values().any(|n| n.info.job == job && n.info.node == node) {
                    continue;
                }
                if restarts.get(&key).is_some_and(|r| r.fails >= MAX_FAILS || Instant::now() < r.after) {
                    continue;
                }
                let slot = next_slot;
                next_slot = next_slot.checked_add(1).unwrap_or(1);
                let info = NodeInfo { slot, job: job.clone(), node: node.clone() };
                match start(&info, name, hash, interval_ms, thresholds, out, tx) {
                    Ok(n) => {
                        if send(out, vec![], AgentMsg::Node(info)).is_err() {
                            break;
                        }
                        nodes.insert(slot, n);
                    }
                    Err(e) => {
                        let msg = format!("cannot start an agent on {node} for job {job}: {e}");
                        if said.insert(msg.clone()) {
                            let _ = send(out, vec![], AgentMsg::Error(msg));
                        }
                    }
                }
            }
        }

        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ev::Viewer(Frame { route, msg })) => match (&route[..], msg) {
                (_, ViewerMsg::Bye) if route.is_empty() => break Ok(()),
                ([], ViewerMsg::Subscribe { interval_ms: i, .. }) => {
                    interval_ms = i;
                    for n in nodes.values_mut() {
                        tell(n, ViewerMsg::Subscribe { interval_ms, detail: false });
                    }
                }
                ([], ViewerMsg::Configure(t)) => {
                    thresholds = t;
                    for n in nodes.values_mut() {
                        tell(n, ViewerMsg::Configure(t));
                    }
                }
                ([slot], msg) => {
                    if let Some(n) = nodes.get_mut(slot) {
                        tell(n, msg);
                    }
                }
                _ => {}
            },
            Ok(Ev::ViewerGone) => break Ok(()),
            Ok(Ev::NodeEnded(slot, stderr)) => {
                if let Some(mut n) = nodes.remove(&slot) {
                    let status = n.child.wait().ok();
                    let key = (n.info.job.clone(), n.info.node.clone());
                    let r = restarts.entry(key).or_insert(Restart { after: Instant::now(), fails: 0 });
                    r.fails += 1;
                    r.after = Instant::now() + RESTART;
                    // Said once per cause: a node that cannot run the agent
                    // fails the same way every time.
                    let why = node_failure(&n.info, status.and_then(|s| s.code()), &stderr);
                    if r.fails >= MAX_FAILS || why.contains("is not there") {
                        r.fails = MAX_FAILS;
                        if said.insert(why.clone()) {
                            let _ = send(out, vec![], AgentMsg::Error(why));
                        }
                    }
                    if send(out, vec![], AgentMsg::NodeGone(slot)).is_err() {
                        break Ok(());
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
        }
    };
    for (_, n) in nodes.drain() {
        stop(n);
    }
    result
}

/// The alert for a job that left the queue, with what `sacct` says of how.
fn end_note(job: &Job) -> Note {
    let how = match slurm::ended(&job.id) {
        Some(end) => end.describe(),
        None => format!("left the queue after {}", super::alerts::span(job.elapsed_s * 1000)),
    };
    let name = if job.name.is_empty() { String::new() } else { format!(" {}", job.name) };
    Note {
        kind: AlertKind::JobEnded,
        subject: format!("job {}", job.id),
        message: format!("job {}{name} {how}", job.id),
    }
}

/// Why a node agent ended, in words.
fn node_failure(info: &NodeInfo, code: Option<i32>, stderr: &str) -> String {
    let at = format!("{} (job {})", info.node, info.job);
    match code {
        Some(crate::remote::EXIT_MISSING) => format!(
            "the agent is not there on {at}: the node does not share your home directory with the login node, \
             which nerdfleet needs for now"
        ),
        Some(crate::remote::EXIT_MISMATCH) => format!("the agent on {at} did not match this build: refusing to run it"),
        Some(crate::remote::EXIT_BAD_DIR) => {
            format!("~/.cache/nerdfleet on {at} is not private (it must be yours, mode 700): refusing to use it")
        }
        _ if stderr.contains("Exec format error") || stderr.contains("cannot execute binary") => format!(
            "the agent cannot run on {at}: the node is another architecture than the login node, \
             which nerdfleet does not support yet"
        ),
        _ => {
            let last = crate::text::clean(stderr.trim().lines().last().unwrap_or_default());
            if last.is_empty() {
                format!("the agent on {at} ended")
            } else {
                format!("the agent on {at} ended: {last}")
            }
        }
    }
}

fn tell(n: &mut Node, msg: ViewerMsg) {
    if let Some(w) = &mut n.stdin {
        if write_frame(w, &Frame { route: vec![], msg }).and_then(|_| w.flush()).is_err() {
            n.stdin = None;
        }
    }
}

/// Starts the agent for `info`, and a thread passing its frames on with
/// its slot as their route.
fn start(
    info: &NodeInfo,
    name: &str,
    hash: &str,
    interval_ms: u32,
    thresholds: AlertThresholds,
    out: &Out,
    tx: &Sender<Ev>,
) -> anyhow::Result<Node> {
    let mut child = srun(&info.job, &info.node, name, hash)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run srun: {e}"))?;
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("piped"));
    let stderr = child.stderr.take().expect("piped");
    let errs = Arc::new(Mutex::new(String::new()));
    {
        let errs = errs.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stderr = stderr;
            let mut chunk = [0u8; 1024];
            while let Ok(n @ 1..) = stderr.read(&mut chunk) {
                let mut e = errs.lock().unwrap();
                e.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if e.len() > 4096 {
                    let cut = e.len() - 4096;
                    let cut = (cut..e.len()).find(|&i| e.is_char_boundary(i)).unwrap_or(e.len());
                    e.drain(..cut);
                }
            }
        });
    }
    let slot = info.slot;
    let started = Arc::new(AtomicBool::new(false));
    let ended = Arc::new(AtomicBool::new(false));
    {
        let (started, ended, errs) = (started.clone(), ended.clone(), errs.clone());
        let pid = child.id() as i32;
        std::thread::spawn(move || {
            let until = Instant::now() + START_TIMEOUT;
            while Instant::now() < until {
                if started.load(Ordering::SeqCst) || ended.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if !started.load(Ordering::SeqCst) && !ended.load(Ordering::SeqCst) {
                errs.lock().unwrap().push_str(&format!(
                    "\nsrun did not start the agent within {}s (no room for another step in the job?)",
                    START_TIMEOUT.as_secs()
                ));
                // SAFETY: signalling srun, which has not ended, so not reaped.
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        });
    }
    let (out, tx) = (out.clone(), tx.clone());
    std::thread::spawn(move || {
        // A node agent answers only to its own route: whatever route it
        // claims, it gets this one.
        while let Ok(Some(f)) = read_frame::<_, Frame<AgentMsg>>(&mut stdout) {
            started.store(true, Ordering::SeqCst);
            if !f.route.is_empty() {
                continue;
            }
            if send(&out, vec![slot], f.msg).is_err() {
                break;
            }
        }
        ended.store(true, Ordering::SeqCst);
        // Let stderr finish, for the reason it ended.
        std::thread::sleep(Duration::from_millis(200));
        let e = errs.lock().unwrap().clone();
        let _ = tx.send(Ev::NodeEnded(slot, e));
    });
    let mut node = Node { info: info.clone(), stdin: child.stdin.take(), child };
    tell(&mut node, ViewerMsg::Subscribe { interval_ms, detail: false });
    tell(&mut node, ViewerMsg::Configure(thresholds));
    Ok(node)
}

/// Ends a node agent: closing its stdin ends it, and srun with it; a
/// SIGTERM to srun ends the step if that does not.
fn stop(mut n: Node) {
    drop(n.stdin.take());
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if let Ok(Some(_)) = n.child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: signalling a child we started and have not reaped.
    unsafe { libc::kill(n.child.id() as i32, libc::SIGTERM) };
    let _ = n.child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, state: &str, nodes: &[&str]) -> Job {
        Job {
            id: id.into(),
            state: state.into(),
            node_count: nodes.len() as u32,
            nodes: nodes.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn every_running_job_gets_its_first_nodes_first() {
        let jobs = [
            job("1", "RUNNING", &["a1", "a2", "a3", "a4"]),
            job("2", "PENDING", &[]),
            job("3", "RUNNING", &["b1", "b2"]),
            job("4", "COMPLETING", &["c1"]),
        ];
        let w = wanted(&jobs, 4);
        let s = |j: &str, n: &str| (j.to_string(), n.to_string());
        assert_eq!(w, [s("1", "a1"), s("3", "b1"), s("1", "a2"), s("3", "b2")]);
        assert_eq!(wanted(&jobs, 100).len(), 6);
        assert!(wanted(&jobs, 0).is_empty());
    }

    #[test]
    fn srun_runs_the_checked_agent_inside_the_job() {
        let cmd = srun("4242", "gpu-node-01", "agent-0.2.7-x86_64-linux-abc", "deadbeef");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(cmd.get_program(), "srun");
        assert!(args.contains(&"--jobid=4242".into()) && args.contains(&"--nodelist=gpu-node-01".into()));
        assert!(args.contains(&"--overlap".into()) && args.contains(&"--unbuffered".into()));
        let script = &args[args.iter().position(|a| a == "-c").unwrap() + 1];
        assert!(script.contains("sha256sum") && script.ends_with("agent --stdio"));
        assert_eq!(&args[args.len() - 2..], ["agent-0.2.7-x86_64-linux-abc", "deadbeef"]);
    }

    #[test]
    fn node_failures_say_what_to_do() {
        let info = NodeInfo { slot: 1, job: "7".into(), node: "gpu-node-01".into() };
        assert!(node_failure(&info, Some(97), "").contains("does not share your home"));
        assert!(node_failure(&info, Some(126), "sh: agent: cannot execute binary file: Exec format error")
            .contains("architecture"));
        assert!(node_failure(&info, Some(1), "srun: error: Unable to create step\n").ends_with("Unable to create step"));
    }
}

//! Asking Slurm about the user's jobs: `squeue` for the queue, `sacct` for
//! how a job ended. The commands run on the login node, as the user, with
//! plain delimited output: `--json` needs a plugin not every site builds.
//!
//! Everything here parses text that the cluster prints, so the parsers are
//! pure functions, and anything they cannot read is left out rather than
//! guessed at.

use crate::model::Job;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long a Slurm command may take: a busy controller can be slow, a
/// dead one never answers.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Nodes one job's list may expand to.
const MAX_NODES: usize = 4096;

/// `squeue`'s format. The name goes last: it is the one field that may
/// hold the separator.
pub const SQUEUE_FORMAT: &str = "%i|%T|%P|%D|%M|%l|%b|%R|%j";

/// Runs `cmd` and returns its output, or why it failed in words.
pub fn run(mut cmd: Command) -> anyhow::Result<String> {
    use std::io::Read;
    let program = cmd.get_program().to_string_lossy().to_string();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run {program}: {e}"))?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let until = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("{program} did not answer within {}s", TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if !status.success() {
        let why = crate::text::clean(stderr.trim());
        anyhow::bail!("{program} failed: {}", if why.is_empty() { status.to_string() } else { why });
    }
    Ok(stdout)
}

/// The user's jobs, as `squeue` lists them now.
pub fn jobs() -> anyhow::Result<Vec<Job>> {
    let mut cmd = Command::new("squeue");
    // By uid rather than `--me`, which older Slurm does not know.
    // SAFETY: getuid has no failure modes.
    let uid = unsafe { libc::getuid() };
    cmd.arg(format!("--user={uid}")).args(["--noheader", "--array", "--format", SQUEUE_FORMAT]);
    Ok(parse_squeue(&run(cmd)?))
}

/// How job `id` ended, from `sacct`: its state, exit code and run time.
pub fn ended(id: &str) -> Option<End> {
    let mut cmd = Command::new("sacct");
    cmd.args(["--jobs", id, "--noheader", "--parsable2", "--allocations", "--format", "State,ExitCode,Elapsed"]);
    parse_sacct(&run(cmd).ok()?)
}

/// One `squeue` line per job: id, state, partition, nodes, elapsed, limit,
/// resources per node, reason or node list, name.
pub fn parse_squeue(text: &str) -> Vec<Job> {
    text.lines().filter_map(parse_squeue_line).collect()
}

fn parse_squeue_line(line: &str) -> Option<Job> {
    let f: Vec<&str> = line.splitn(9, '|').collect();
    let [id, state, partition, nodes, elapsed, limit, tres, where_, name] = f[..] else { return None };
    let id = id.trim();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_[]-,%+".contains(&b)) {
        return None;
    }
    let state = state.trim().to_string();
    let where_ = where_.trim();
    let (reason, node_list) = match where_.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        Some(reason) => (reason.to_string(), Vec::new()),
        None if where_.is_empty() => (String::new(), Vec::new()),
        None => (String::new(), expand_hostlist(where_).unwrap_or_default()),
    };
    Some(Job {
        id: id.to_string(),
        name: name.trim_end().to_string(),
        state,
        partition: partition.trim().to_string(),
        node_count: nodes.trim().parse().unwrap_or(0),
        nodes: node_list,
        elapsed_s: parse_duration(elapsed).unwrap_or(0),
        // Some sites write no limit as a year or more.
        limit_s: parse_duration(limit).filter(|l| *l < 365 * 86400).unwrap_or(0),
        reason,
        tres: tres.trim().to_string(),
    })
}

/// Slurm's durations: `SS`, `MM:SS`, `HH:MM:SS`, `D-HH`, `D-HH:MM`,
/// `D-HH:MM:SS`. `UNLIMITED`, `NOT_SET` and the like are none.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest.split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (h, m, sec) = match (s.contains('-'), parts.as_slice()) {
        // After a day count, the first part is hours.
        (true, &[h]) => (h, 0, 0),
        (true, &[h, m]) => (h, m, 0),
        (_, &[h, m, sec]) => (h, m, sec),
        (false, &[m, sec]) => (0, m, sec),
        (false, &[sec]) => (0, 0, sec),
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + m) * 60 + sec)
}

/// Slurm's compressed host lists: `node01`, `node[01-04,07]`,
/// `gpu-[1-2],cpu-3`, `rack[1-2]-n[1-2]`. Leading zeros are kept. None for
/// what does not read as one, or expands past `MAX_NODES`.
pub fn expand_hostlist(list: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for item in split_top(list.trim())? {
        let mut names = vec![String::new()];
        let mut rest = item;
        while !rest.is_empty() {
            match rest.find('[') {
                None => {
                    for n in &mut names {
                        n.push_str(rest);
                    }
                    rest = "";
                }
                Some(open) => {
                    let close = open + rest[open..].find(']')?;
                    let prefix = &rest[..open];
                    let choices = expand_ranges(&rest[open + 1..close])?;
                    let mut next = Vec::with_capacity(names.len() * choices.len());
                    for n in &names {
                        for c in &choices {
                            next.push(format!("{n}{prefix}{c}"));
                            if next.len() + out.len() > MAX_NODES {
                                return None;
                            }
                        }
                    }
                    names = next;
                    rest = &rest[close + 1..];
                }
            }
        }
        out.extend(names);
    }
    let valid = |n: &String| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    (!out.is_empty() && out.iter().all(valid)).then_some(out)
}

/// Splits at commas outside brackets.
fn split_top(s: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0i32, 0);
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        if !(0..=1).contains(&depth) {
            return None;
        }
    }
    (depth == 0).then(|| {
        parts.push(&s[start..]);
        parts
    })
}

/// `01-04,07` to `01 02 03 04 07`, keeping the width of zero-padded numbers.
fn expand_ranges(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for r in s.split(',') {
        let (a, b) = r.split_once('-').unwrap_or((r, r));
        let width = a.len();
        let (lo, hi): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
        if hi < lo || hi - lo > MAX_NODES as u64 {
            return None;
        }
        for n in lo..=hi {
            out.push(format!("{n:0width$}"));
        }
    }
    Some(out)
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq)]
pub struct End {
    /// `COMPLETED`, `FAILED`, `TIMEOUT`, `OUT_OF_MEMORY`, `CANCELLED`,
    /// `NODE_FAIL`, ...
    pub state: String,
    /// The exit code, and the signal that ended it if one did.
    pub exit: (i32, i32),
    pub elapsed_s: u64,
}

impl End {
    /// For an alert: `FAILED with exit code 1 after 3h 2m`.
    pub fn describe(&self) -> String {
        let how = match self.state.as_str() {
            "COMPLETED" => "completed".to_string(),
            "FAILED" => format!("failed with exit code {}", self.exit.0),
            "TIMEOUT" => "hit its time limit".to_string(),
            "OUT_OF_MEMORY" => "ran out of memory".to_string(),
            "NODE_FAIL" => "lost a node".to_string(),
            "PREEMPTED" => "was preempted".to_string(),
            "CANCELLED" => "was cancelled".to_string(),
            other => other.to_lowercase().replace('_', " "),
        };
        let signal = if self.exit.1 != 0 && self.state != "CANCELLED" {
            format!(" (signal {})", self.exit.1)
        } else {
            String::new()
        };
        format!("{how}{signal} after {}", crate::agent::alerts::span(self.elapsed_s * 1000))
    }
}

/// `sacct --parsable2` with State, ExitCode and Elapsed, for one job's
/// allocation: `CANCELLED by 1000|0:15|01:02:03`.
pub fn parse_sacct(text: &str) -> Option<End> {
    let line = text.lines().find(|l| !l.trim().is_empty())?;
    let f: Vec<&str> = line.trim().split('|').collect();
    let [state, exit, elapsed] = f[..] else { return None };
    let state = state.split_whitespace().next()?.to_string();
    if !state.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
        return None;
    }
    let (code, signal) = exit.split_once(':').unwrap_or((exit, "0"));
    Some(End {
        state,
        exit: (code.parse().unwrap_or(0), signal.parse().unwrap_or(0)),
        elapsed_s: parse_duration(elapsed).unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_in_every_slurm_form() {
        assert_eq!(parse_duration("0:42"), Some(42));
        assert_eq!(parse_duration("12:05"), Some(12 * 60 + 5));
        assert_eq!(parse_duration("3:02:01"), Some(3 * 3600 + 2 * 60 + 1));
        assert_eq!(parse_duration("1-02:03:04"), Some(86400 + 2 * 3600 + 3 * 60 + 4));
        assert_eq!(parse_duration("2-00"), Some(2 * 86400));
        assert_eq!(parse_duration("1-12:30"), Some(86400 + 12 * 3600 + 30 * 60));
        assert_eq!(parse_duration("17"), Some(17));
        for none in ["UNLIMITED", "NOT_SET", "INVALID", "", "1:2:3:4"] {
            assert_eq!(parse_duration(none), None, "{none}");
        }
    }

    #[test]
    fn host_lists_expand() {
        let e = |s: &str| expand_hostlist(s).unwrap();
        assert_eq!(e("gpu-node-01"), ["gpu-node-01"]);
        assert_eq!(e("node[01-03,07]"), ["node01", "node02", "node03", "node07"]);
        assert_eq!(e("gpu-[1-2],cpu-3"), ["gpu-1", "gpu-2", "cpu-3"]);
        assert_eq!(e("rack[1-2]-n[1-2]"), ["rack1-n1", "rack1-n2", "rack2-n1", "rack2-n2"]);
        assert_eq!(e("n[8-10]"), ["n8", "n9", "n10"]);
        for bad in ["node[01-", "node]", "node[a-b]", "node[3-1]", "a b", "node[0-99999]", "", "x;y"] {
            assert_eq!(expand_hostlist(bad), None, "{bad}");
        }
    }

    #[test]
    fn squeue_lines_become_jobs() {
        let text = "\
4242|RUNNING|gpu|2|1:02:03|1-00:00:00|gres/gpu:4|gpu-node-[01-02]|train-llm
4243|PENDING|gpu|4|0:00|4:00:00|gres/gpu:a100:8|(Priority)|eval | sweep
4244_7|RUNNING|cpu|1|5:00|UNLIMITED|N/A|cpu-node-3|array task
not a job line
";
        let jobs = parse_squeue(text);
        assert_eq!(jobs.len(), 3);
        let j = &jobs[0];
        assert_eq!((j.id.as_str(), j.name.as_str(), j.state.as_str()), ("4242", "train-llm", "RUNNING"));
        assert_eq!(j.nodes, ["gpu-node-01", "gpu-node-02"]);
        assert_eq!((j.node_count, j.elapsed_s, j.limit_s), (2, 3723, 86400));
        assert_eq!(j.tres, "gres/gpu:4");
        assert!(j.running());
        let p = &jobs[1];
        assert_eq!((p.reason.as_str(), p.name.as_str()), ("Priority", "eval | sweep"));
        assert!(p.nodes.is_empty() && !p.running());
        assert_eq!((jobs[2].id.as_str(), jobs[2].limit_s), ("4244_7", 0));
        assert_eq!(parse_squeue("1|RUNNING|gpu|1|0:05|365-00:00:00|N/A|n1|x")[0].limit_s, 0, "a year is no limit");
    }

    #[test]
    fn sacct_says_how_a_job_ended() {
        let e = parse_sacct("FAILED|1:0|03:02:00\n").unwrap();
        assert_eq!(e.describe(), "failed with exit code 1 after 3h 2m");
        let e = parse_sacct("CANCELLED by 1000|0:15|00:10:00").unwrap();
        assert_eq!((e.state.as_str(), e.describe().as_str()), ("CANCELLED", "was cancelled after 10m"));
        assert_eq!(parse_sacct("TIMEOUT|0:0|1-00:00:00").unwrap().describe(), "hit its time limit after 1d 0h");
        assert_eq!(
            parse_sacct("OUT_OF_MEMORY|0:125|00:05:00").unwrap().describe(),
            "ran out of memory (signal 125) after 5m"
        );
        let ok = parse_sacct("COMPLETED|0:0|02:00:00").unwrap();
        assert_eq!(ok.describe(), "completed after 2h 0m");
        assert_eq!(parse_sacct(""), None);
        assert_eq!(parse_sacct("weird; text|0:0|1:00"), None);
    }

    #[test]
    fn commands_that_fail_or_hang_say_so() {
        let mut c = Command::new("sh");
        c.args(["-c", "echo nope >&2; exit 3"]);
        assert!(run(c).unwrap_err().to_string().contains("nope"));
        assert!(run(Command::new("nerdfleet-no-such-command")).unwrap_err().to_string().contains("cannot run"));
    }
}

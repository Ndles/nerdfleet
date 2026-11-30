//! A Slurm cluster up close: the user's jobs, each running one with the
//! nodes it runs on and their load, and the cluster's alerts. Enter on a
//! node shows it as any host is shown, from the agent the relay started
//! there.

use super::app::HostView;
use super::ui::{fit, job_color, job_detail, keys_line, node_summary};
use crate::conn::State;
use nerdmux::embed::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

/// Alerts listed below the jobs.
const ALERTS: usize = 8;

/// The slots of the nodes with agents, in the order the screen lists them:
/// by job as `squeue` lists them, then by node within each job.
pub fn order(h: &HostView) -> Vec<u16> {
    let mut out = Vec::new();
    for j in &h.jobs {
        for node in &j.nodes {
            if let Some(n) = h.nodes.iter().find(|n| n.info.job == j.id && &n.info.node == node) {
                out.push(n.info.slot);
            }
        }
    }
    out
}

/// The node selected, by slot: it stays on its node while jobs come and go
/// around it, and falls back to the first node when its own is gone.
pub fn resolve(h: &HostView, sel: Option<u16>) -> Option<u16> {
    let order = order(h);
    sel.filter(|s| order.contains(s)).or_else(|| order.first().copied())
}

/// The node above or below the selected one.
pub fn step(h: &HostView, sel: Option<u16>, down: bool) -> Option<u16> {
    let order = order(h);
    let at = resolve(h, sel).and_then(|s| order.iter().position(|o| *o == s))?;
    let at = if down { (at + 1).min(order.len() - 1) } else { at.saturating_sub(1) };
    order.get(at).copied()
}

/// Alerts this recent stand out on the cluster's screen, seen or not.
const FRESH_MS: u64 = 15 * 60 * 1000;

pub struct ClusterUi<'a> {
    pub theme: &'a Theme,
    pub host: &'a HostView,
    pub sel: Option<u16>,
    pub own_bg: bool,
}

impl ClusterUi<'_> {
    pub fn draw(&self, area: Rect, buf: &mut Buffer) {
        let t = self.theme;
        let h = self.host;
        let bg = if self.own_bg { t.bg } else { Color::Reset };
        buf.set_style(area, Style::default().bg(bg).fg(t.fg));
        let dim = Style::default().fg(t.dim);

        let bar = Rect { height: 1, ..area };
        buf.set_style(bar, Style::default().bg(t.status_bg).fg(t.status_fg));
        let mut left = vec![
            Span::styled(" nërdfleet ", Style::default().bg(t.accent).fg(t.accent_fg).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" › {} ", h.name), Style::default().fg(t.status_fg).add_modifier(Modifier::BOLD)),
        ];
        match &h.state {
            State::Live => {}
            State::Down(_, retry) => {
                left.push(Span::styled(" down ", Style::default().fg(t.red)));
                left.extend(super::ui::retry_line(t, retry));
            }
            _ => left.push(Span::styled(" not live ", Style::default().fg(t.red))),
        }
        let left = Line::from(left);
        let left_w = left.width() as u16;
        left.render(bar, buf);
        let all =
            [("↑↓", "node"), ("⏎", "open"), ("c", "clear alerts"), ("s", "terminal"), ("Esc", "back"), ("q", "quit")];
        for n in (3..=all.len()).rev() {
            let keys = keys_line(t, &all[..n]);
            let kw = keys.width() as u16;
            if area.width > left_w.max(30) + kw {
                keys.render(Rect { x: area.x + area.width - kw, width: kw, ..bar }, buf);
                break;
            }
        }

        let inner = Rect {
            x: area.x + 1,
            y: area.y + 1,
            width: area.width.saturating_sub(2),
            height: area.height.saturating_sub(1),
        };
        let w = inner.width as usize;
        let mut lines = vec![Line::from("")];
        if h.jobs.is_empty() {
            let text = if h.live() { "No jobs of yours in the queue." } else { "Waiting for the cluster…" };
            lines.push(Line::from(Span::styled(text, dim)));
        }
        let selected = resolve(h, self.sel);
        for j in &h.jobs {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} {} ", if j.running() { "●" } else { "○" }, j.id),
                    Style::default().fg(job_color(t, &j.state)),
                ),
                Span::styled(j.name.clone(), Style::default().fg(t.fg).add_modifier(Modifier::BOLD)),
                Span::styled(format!("  {} · {}", j.state.to_lowercase(), j.partition), dim),
                Span::styled(fit(&format!("  {}", job_detail(j)), w.saturating_sub(j.name.len() + 30)), dim),
            ]));
            for node in &j.nodes {
                let agent = h.nodes.iter().find(|n| n.info.job == j.id && &n.info.node == node);
                let (mark, text, style) = match agent {
                    Some(n) if Some(n.info.slot) == selected => {
                        ("▸", node_summary(&n.view), Style::default().fg(t.fg).add_modifier(Modifier::REVERSED))
                    }
                    Some(n) => (" ", node_summary(&n.view), Style::default().fg(t.fg)),
                    // Past the limit; or starting, or its job ending.
                    None if h.nodes.len() >= crate::model::RELAY_MAX_NODES => {
                        (" ", format!("not watched: at most {} nodes are", crate::model::RELAY_MAX_NODES), dim)
                    }
                    None => (" ", "no agent".to_string(), dim),
                };
                lines.push(Line::from(Span::styled(fit(&format!("  {mark} {node:<20} {text}"), w), style)));
            }
        }

        let alerts: Vec<_> = h.alerts.iter().rev().take(ALERTS).collect();
        if !alerts.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("Alerts", Style::default().fg(t.fg).add_modifier(Modifier::BOLD))));
            for a in alerts {
                let when = super::ui::clock(a.time_ms);
                let fresh = super::app::now_ms().saturating_sub(a.time_ms) < FRESH_MS;
                let color = if a.id > h.read_up_to || fresh { t.red } else { t.dim };
                lines.push(Line::from(vec![
                    Span::styled(format!("{when}  "), dim),
                    Span::styled(fit(&a.message, w.saturating_sub(when.len() + 2)), Style::default().fg(color)),
                ]));
            }
        }
        for p in h.problems.iter().rev().take(3) {
            lines.push(Line::from(Span::styled(fit(&format!("! {p}"), w), Style::default().fg(t.yellow))));
        }
        Paragraph::new(lines).render(inner, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Access, Host};
    use crate::model::{AgentMsg, Alert, AlertKind, Cpu, Gpu, GpuInfo, Inventory, Job, Mem, NodeInfo, Sample, Vendor};

    fn render(f: impl Fn(Rect, &mut Buffer), w: u16, h: u16) -> String {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        f(area, &mut buf);
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn cluster() -> HostView {
        let mut v = HostView::new(&Host { name: "cluster".into(), access: Access::Ssh("login".into()), slurm: true });
        v.set_state(State::Live);
        let job = |id: &str, name: &str, state: &str, nodes: &[&str], reason: &str| Job {
            id: id.into(),
            name: name.into(),
            state: state.into(),
            partition: "gpu".into(),
            node_count: nodes.len().max(1) as u32,
            nodes: nodes.iter().map(|n| n.to_string()).collect(),
            elapsed_s: if state == "RUNNING" { 3 * 3600 + 120 } else { 0 },
            limit_s: 24 * 3600,
            reason: reason.into(),
            tres: "gres/gpu:4".into(),
        };
        // squeue's order, which is not the ids' order as text.
        v.apply(AgentMsg::Jobs(vec![
            job("999", "finetune", "RUNNING", &["gpu-node-03"], ""),
            job("4242", "train-llm", "RUNNING", &["gpu-node-01", "gpu-node-02"], ""),
            job("4243", "eval-sweep", "PENDING", &[], "Priority"),
        ]));
        for (slot, job, node) in [(1u16, "4242", "gpu-node-01"), (2, "4242", "gpu-node-02"), (3, "999", "gpu-node-03")]
        {
            v.apply(AgentMsg::Node(NodeInfo { slot, job: job.into(), node: node.into() }));
            let gpu = GpuInfo {
                vendor: Vendor::Nvidia,
                name: "H100".into(),
                bus: String::new(),
                mem_total: Some(80 << 30),
                shared_total: None,
                unified: false,
                power_limit_w: None,
                metrics: true,
            };
            let inv = Inventory {
                hostname: node.into(),
                threads: 2,
                mem_total: 1 << 40,
                gpus: vec![gpu; 4],
                ..Default::default()
            };
            v.apply_node(slot, AgentMsg::Inventory(inv));
            let g = Gpu { util: Some(90), mem_used: Some(61 << 30), ..Default::default() };
            let s = Sample {
                time_ms: 1,
                cpu: Cpu { busy: 0.34, cores: vec![30, 40], load: [1.0; 3] },
                mem: Mem { total: 1 << 40, available: 1 << 39, ..Default::default() },
                gpus: vec![g; 4],
                ..Default::default()
            };
            v.apply_node(slot, AgentMsg::Sample(s));
        }
        v.apply_node(
            1,
            AgentMsg::Alerts(vec![Alert {
                id: 1,
                time_ms: 1,
                kind: AlertKind::TrainingStalled,
                subject: "torchrun train.py".into(),
                message: "torchrun train.py: GPUs idle for 10m".into(),
            }]),
        );
        v
    }

    #[test]
    fn the_cluster_shows_jobs_nodes_and_node_alerts() {
        let v = cluster();
        let theme = Theme::default();
        // Up and down follow the screen: first the job listed first.
        assert_eq!(order(&v), [3, 1, 2]);
        assert_eq!(resolve(&v, None), Some(3));
        assert_eq!(step(&v, Some(1), true), Some(2));
        assert_eq!(step(&v, Some(2), true), Some(2), "the last stays");
        assert_eq!(resolve(&v, Some(9)), Some(3), "a node gone falls back to the first");
        let screen =
            render(|a, b| ClusterUi { theme: &theme, host: &v, sel: Some(2), own_bg: false }.draw(a, b), 110, 18);
        println!("{screen}");
        assert!(screen.contains("4242 train-llm") && screen.contains("4243 eval-sweep"));
        assert!(screen.contains("Priority"));
        assert!(screen.contains("▸ gpu-node-02"), "the selection");
        assert!(screen.contains("4 GPUs 90% 244G/320G") || screen.contains("4 GPUs 90%"), "{screen}");
        assert!(screen.contains("gpu-node-01 (job 4242): torchrun train.py: GPUs idle for 10m"));
        let card = render(
            |a, b| {
                super::super::ui::Ui {
                    theme: &theme,
                    hosts: std::slice::from_ref(&v),
                    selected: 0,
                    scroll: &mut 0,
                    config_path: std::path::Path::new("/x"),
                }
                .draw(a, b)
            },
            80,
            16,
        );
        println!("{card}");
        assert!(card.contains("2 running · 1 waiting") && card.contains("gpu-node-01  CPU 34%"));
    }
}

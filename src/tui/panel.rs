//! One subsystem per terminal: `sysdash tui <panel>`, for tiling the dashboard as separate Rex
//! panes. Laid out for a phone's ~50 columns; anything that doesn't fit the height is dropped,
//! least important first, so a panel stays readable when the on-screen keyboard is up.

use std::{
    collections::VecDeque,
    str::FromStr,
    time::{Duration, Instant},
};

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};

use super::{FAILING_EVERY, FRAME, Palette, level_style, quit_pressed, status_line};
use crate::{
    agents::{Agent, Agents},
    metrics::{self, Snapshot},
    systemd::{Failing, Systemd},
    views::{Band, Meter, Overview, ProcessList, ProcessSort, agent_label, bytes},
};

/// Agents are re-read this often; each read asks Rex about every terminal.
const AGENTS_EVERY: Duration = Duration::from_secs(5);
/// Network samples kept, matching the two minutes of the CPU and memory history.
const NET_HISTORY: usize = 60;
/// The network charts' smallest full scale, so idle chatter doesn't look like load.
const NET_FLOOR: f32 = 64.0 * 1024.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    /// The host, its failing services, and CPU.
    Cpu,
    Memory,
    /// Disks, and the battery if there is one.
    Storage,
    Network,
    Agents,
    Processes,
}

impl Panel {
    pub const ALL: [Self; 6] =
        [Self::Cpu, Self::Memory, Self::Storage, Self::Network, Self::Agents, Self::Processes];

    /// Its name on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Agents => "agents",
            Self::Processes => "processes",
        }
    }
}

impl FromStr for Panel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|p| p.name() == s)
            .ok_or_else(|| format!("unknown panel {s:?}; one of {}", Self::ALL.map(Self::name).join(", ")))
    }
}

/// What the panels draw beyond the snapshot. Each panel only fills in what it shows.
#[derive(Default)]
struct Extra {
    failing: Vec<Failing>,
    agents: Vec<Agent>,
    /// Bytes per second over all interfaces, oldest first.
    rx: VecDeque<f32>,
    tx: VecDeque<f32>,
}

/// Runs one panel until the user quits.
pub async fn run(panel: Panel, p: &Palette) -> std::io::Result<()> {
    let mut snapshots = metrics::spawn();
    let systemd = if panel == Panel::Cpu { Some(Systemd::connect().await) } else { None };
    let agent_source = Agents::new();
    let mut extra = Extra::default();
    let mut read_at: Option<Instant> = None;

    let mut terminal = ratatui::init();
    let result = loop {
        match quit_pressed() {
            Ok(false) => {}
            Ok(true) => break Ok(()),
            Err(e) => break Err(e),
        }
        let fresh = snapshots.has_changed().unwrap_or(false);
        let s = snapshots.borrow_and_update().clone();
        if fresh {
            push(&mut extra.rx, s.networks.iter().map(|n| n.rx_rate).sum::<u64>() as f32);
            push(&mut extra.tx, s.networks.iter().map(|n| n.tx_rate).sum::<u64>() as f32);
        }
        let due = |every: Duration| read_at.is_none_or(|t| t.elapsed() >= every);
        match (panel, &systemd) {
            (Panel::Cpu, Some(systemd)) if due(FAILING_EVERY) => {
                extra.failing = systemd.failing().await;
                read_at = Some(Instant::now());
            }
            // Wait for the first sample: agents are found among its processes.
            (Panel::Agents, _) if due(AGENTS_EVERY) && !s.host.name.is_empty() => {
                extra.agents = agent_source.list(&s).await.agents;
                read_at = Some(Instant::now());
            }
            _ => {}
        }
        if let Err(e) = terminal.draw(|f| draw(f, panel, &s, &extra, p)) {
            break Err(e);
        }
        tokio::time::sleep(FRAME).await;
    };
    ratatui::restore();
    result
}

fn push(history: &mut VecDeque<f32>, value: f32) {
    if history.len() == NET_HISTORY {
        history.pop_front();
    }
    history.push_back(value);
}

fn draw(f: &mut Frame, panel: Panel, s: &Snapshot, extra: &Extra, p: &Palette) {
    // A blank row on top when there's room for one; the pane border closes the bottom.
    let mut area = f.area().inner(Margin { horizontal: 2, vertical: 0 });
    if area.height > 5 {
        area.y += 1;
        area.height -= 1;
    }
    if s.host.name.is_empty() {
        f.render_widget(Paragraph::new(dim("Gathering the first sample…", p)), area);
        return;
    }
    let o = Overview::new(s);
    match panel {
        Panel::Cpu => cpu(f, area, s, &o, &extra.failing, p),
        Panel::Memory => memory(f, area, s, &o, p),
        Panel::Storage => storage(f, area, &o, p),
        Panel::Network => network(f, area, &o, extra, p),
        Panel::Agents => agents(f, area, &extra.agents, p),
        Panel::Processes => processes(f, area, s, p),
    }
}

fn cpu(f: &mut Frame, area: Rect, s: &Snapshot, o: &Overview, failing: &[Failing], p: &Palette) {
    let band = Band::new(s, failing.to_vec());
    let mut rows = Rows::new(area);
    if area.height >= 9 {
        let host = Span::styled(band.host.clone(), Style::new().add_modifier(Modifier::BOLD));
        pair(f, rows.take(1), vec![host], vec![dim("up ", p), Span::raw(band.uptime.clone())]);
        f.render_widget(Paragraph::new(status_line(&band, p)), rows.take(1));
        rows.take(1);
    }
    let heat = o.temperature.clone().map(|t| vec![Span::raw(t)]).unwrap_or_default();
    let load = vec![dim("load ", p), Span::raw(o.load_1.clone())];
    figure(f, &mut rows, p.cpu, "CPU", &o.cpu, [heat, load], p);
    rows.take(1);
    let threads = rows.take_last(1);
    rows.take_last(1);
    let peak = s.cpu_history.iter().copied().fold(0.0, f32::max);
    let scale = [25.0, 50.0].into_iter().find(|top| peak <= *top).unwrap_or(100.0);
    chart(f, rows.rest(), &s.cpu_history, scale, p.cpu, Some(&format!("{scale:.0}%")), p);
    thread_bars(f, threads, &o.cores, p);
}

fn memory(f: &mut Frame, area: Rect, s: &Snapshot, o: &Overview, p: &Palette) {
    let mut rows = Rows::new(area);
    figure(f, &mut rows, p.mem, "Memory", &o.memory, [vec![Span::raw(o.memory_text.clone())], vec![]], p);
    if let Some((meter, text)) = &o.swap {
        let swap = rows.take_last(2);
        labelled_bar(f, swap, p.mem, "Swap", meter, text, p);
        rows.take_last(1);
    }
    chart(f, rows.rest(), &s.memory_history, 100.0, p.mem, None, p);
}

fn storage(f: &mut Frame, area: Rect, o: &Overview, p: &Palette) {
    let mut rows = Rows::new(area);
    // The battery is the one that changes, so it goes first and is never the one cut off.
    let battery = o.battery.iter().map(|b| (p.warn, "Battery".to_owned(), &b.meter, b.note.as_str()));
    let disks = o.disks.iter().map(|d| (p.disk, format!("Disk {}", d.mount), &d.meter, d.text.as_str()));
    let bars: Vec<_> = battery.chain(disks).collect();
    let spaced = usize::from(area.height) + 1 >= bars.len() * 3;
    for (key, name, meter, text) in bars {
        labelled_bar(f, rows.take(2), key, &name, meter, text, p);
        if spaced {
            rows.take(1);
        }
    }
}

fn network(f: &mut Frame, area: Rect, o: &Overview, extra: &Extra, p: &Palette) {
    let mut rows = Rows::new(area);
    let names = o.networks.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(", ");
    pair(f, rows.take(1), title(p.net, "Network"), vec![dim(&names, p)]);
    let [down, up] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).spacing(2).areas(rows.rest());
    for (area, arrow, rate, history) in [(down, "↓ ", &o.net_rx, &extra.rx), (up, "↑ ", &o.net_tx, &extra.tx)] {
        let mut rows = Rows::new(area);
        let now = Span::styled(rate.clone(), Style::new().add_modifier(Modifier::BOLD));
        f.render_widget(Paragraph::new(Line::from(vec![Span::styled(arrow, Style::new().fg(p.net)), now])), rows.take(1));
        let values: Vec<f32> = history.iter().copied().collect();
        let scale = values.iter().copied().fold(NET_FLOOR, f32::max);
        chart(f, rows.rest(), &values, scale, p.net, None, p);
    }
}

/// Two lines per agent: what it's doing and its state, then where it runs and its load.
fn agents(f: &mut Frame, area: Rect, agents: &[Agent], p: &Palette) {
    let mut rows = Rows::new(area);
    let waiting = agents.iter().filter(|a| a.status == "blocked").count();
    let summary = match waiting {
        0 => dim(&format!("{} running", agents.len()), p),
        n => Span::styled(format!("{n} waiting for you"), Style::new().fg(p.warn).add_modifier(Modifier::BOLD)),
    };
    pair(f, rows.take(1), title(p.cpu, "Agents"), vec![summary]);
    rows.take(1);

    let each = 3; // two lines and a gap
    let fit = usize::from(rows.rest().height + 1) / each;
    // Keep the last slot for the count when some don't fit.
    let shown = if agents.len() > fit { fit.saturating_sub(1) } else { agents.len() };
    for a in &agents[..shown] {
        let (color, strong) = match a.status.as_str() {
            "blocked" => (p.warn, true),
            "error" => (p.fail, true),
            "working" => (p.mem, true),
            "running" => (p.cpu, false),
            _ => (p.dim, false),
        };
        let name = if strong { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
        pair(
            f,
            rows.take(1),
            vec![Span::styled("● ", Style::new().fg(color)), Span::styled(a.title.clone(), name)],
            vec![Span::styled(agent_label(&a.status), Style::new().fg(color))],
        );
        let place = a.workspace.as_deref().unwrap_or("outside Rex");
        pair(
            f,
            rows.take(1),
            vec![dim(&format!("  {} · {place}", a.kind), p)],
            vec![dim(&format!("{:.1}%  {:>8}", a.cpu, bytes(a.memory)), p)],
        );
        rows.take(1);
    }
    if shown < agents.len() {
        f.render_widget(Paragraph::new(dim(&format!("  + {} more", agents.len() - shown), p)), rows.take(1));
    }
}

/// The busiest processes, each over a bar relative to the top one.
fn processes(f: &mut Frame, area: Rect, s: &Snapshot, p: &Palette) {
    let mut rows = Rows::new(area);
    pair(f, rows.take(1), title(p.cpu, "Processes"), vec![dim("   CPU     Memory", p)]);
    rows.take(1);
    for row in ProcessList::new(s, ProcessSort::Cpu).rows {
        if rows.rest().height < 2 {
            break;
        }
        pair(
            f,
            rows.take(1),
            vec![Span::raw(row.name)],
            vec![Span::raw(row.cpu_text), dim(&format!("  {:>9}", row.memory), p)],
        );
        bar(f, rows.take(1), row.cpu_bar, p.cpu, p);
    }
}

/// Hands out an area's rows from the top and bottom; empty areas once it runs out.
struct Rows(Rect);

impl Rows {
    fn new(area: Rect) -> Self {
        Self(area)
    }

    fn take(&mut self, n: u16) -> Rect {
        let n = n.min(self.0.height);
        let top = Rect { height: n, ..self.0 };
        self.0.y += n;
        self.0.height -= n;
        top
    }

    fn take_last(&mut self, n: u16) -> Rect {
        let n = n.min(self.0.height);
        self.0.height -= n;
        Rect { y: self.0.bottom(), height: n, ..self.0 }
    }

    fn rest(&self) -> Rect {
        self.0
    }
}

fn dim(text: &str, p: &Palette) -> Span<'static> {
    Span::styled(text.to_owned(), Style::new().fg(p.dim))
}

/// `■ Name`, the key every view uses for a subsystem.
fn title(key: Color, name: &str) -> Vec<Span<'static>> {
    vec![Span::styled("■ ", Style::new().fg(key)), Span::styled(name.to_owned(), Style::new().add_modifier(Modifier::BOLD))]
}

/// One line with text at both ends. The right side keeps its width; the left is cut with `…`.
fn pair(f: &mut Frame, area: Rect, left: Vec<Span<'static>>, right: Vec<Span<'static>>) {
    let right = Line::from(right);
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(right.width() as u16)]).spacing(2).areas(area);
    let left = Line::from(left);
    let cut = left.width() > usize::from(left_area.width);
    f.render_widget(Paragraph::new(left), left_area);
    if cut && left_area.width > 0 && left_area.height > 0 {
        f.buffer_mut()[(left_area.right() - 1, left_area.y)].set_symbol("…");
    }
    f.render_widget(Paragraph::new(right).alignment(Alignment::Right), right_area);
}

/// The panel's headline: title, then the percentage in three-row digits with two details
/// beside it. Falls back to a single line when the panel is short.
fn figure(f: &mut Frame, rows: &mut Rows, key: Color, name: &str, m: &Meter, details: [Vec<Span<'static>>; 2], p: &Palette) {
    let [first, second] = details;
    if rows.rest().height < 5 {
        let mut head = title(key, name);
        head.push(Span::styled(format!("  {}", m.label), level_style(m.level, p)));
        pair(f, rows.take(1), head, first);
        return;
    }
    let mut first = first;
    match m.level {
        "warn" => first.push(Span::styled("  HIGH", Style::new().fg(p.warn).add_modifier(Modifier::BOLD))),
        "crit" => first.push(Span::styled("  CRITICAL", Style::new().fg(p.fail).add_modifier(Modifier::BOLD))),
        _ => {}
    }
    pair(f, rows.take(1), title(key, name), first);
    let area = rows.take(3);
    let color = if m.level == "crit" { p.fail } else { key };
    let digits = big(m.percent);
    for (i, line) in digits.into_iter().enumerate() {
        let row = Rect { y: area.y + i as u16, height: 1, ..area };
        let mut left = vec![Span::styled(line, Style::new().fg(color))];
        if i == 2 {
            left.push(dim(" %", p));
        }
        pair(f, row, left, if i == 0 { second.clone() } else { vec![] });
    }
}

/// A number as three rows of half-block digits.
fn big(n: u8) -> [String; 3] {
    const DIGITS: [[&str; 3]; 10] = [
        ["█▀▀█", "█  █", "█▄▄█"],
        ["▄█ ", " █ ", "▄█▄"],
        ["▀▀▀█", "█▀▀▀", "█▄▄▄"],
        ["▀▀▀█", " ▀▀█", "▄▄▄█"],
        ["█  █", "▀▀▀█", "   █"],
        ["█▀▀▀", "▀▀▀█", "▄▄▄█"],
        ["█▀▀▀", "█▀▀█", "█▄▄█"],
        ["▀▀▀█", "   █", "   █"],
        ["█▀▀█", "█▀▀█", "█▄▄█"],
        ["█▀▀█", "▀▀▀█", "▄▄▄█"],
    ];
    let digits: Vec<usize> = n.to_string().bytes().map(|b| usize::from(b - b'0')).collect();
    std::array::from_fn(|row| digits.iter().map(|d| DIGITS[*d][row]).collect::<Vec<_>>().join(" "))
}

/// `■ Name  42%      6.3 / 15 GiB` over a full-width bar.
fn labelled_bar(f: &mut Frame, area: Rect, key: Color, name: &str, m: &Meter, text: &str, p: &Palette) {
    let mut rows = Rows::new(area);
    let mut head = title(key, name);
    head.push(Span::styled(format!("  {}", m.label), level_style(m.level, p)));
    pair(f, rows.take(1), head, vec![dim(text, p)]);
    bar(f, rows.take(1), m.percent, if m.level == "crit" { p.fail } else { key }, p);
}

/// A one-row bar, precise to half a column.
fn bar(f: &mut Frame, area: Rect, percent: u8, color: Color, p: &Palette) {
    let width = usize::from(area.width);
    let halves = (usize::from(percent.min(100)) * width * 2 + 50) / 100;
    let mut filled = "━".repeat(halves / 2);
    if halves % 2 == 1 {
        filled.push('╸');
    }
    let track = "─".repeat(width.saturating_sub(halves.div_ceil(2)));
    f.render_widget(Paragraph::new(Line::from(vec![Span::styled(filled, Style::new().fg(color)), dim(&track, p)])), area);
}

/// Every thread's load as a row of equal bars.
fn thread_bars(f: &mut Frame, area: Rect, cores: &[Meter], p: &Palette) {
    let areas = Layout::horizontal(cores.iter().map(|_| Constraint::Fill(1))).spacing(1).split(area);
    for (core, area) in cores.iter().zip(areas.iter()) {
        bar(f, *area, core.percent, if core.level == "crit" { p.fail } else { p.cpu }, p);
    }
}

/// History as a filled area with a bright edge, newest on the right, stretched to the width.
/// `scale` is the value at full height, labelled in the top-left corner when given.
fn chart(f: &mut Frame, area: Rect, values: &[f32], scale: f32, color: Color, label: Option<&str>, p: &Palette) {
    const EIGHTHS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    if area.height < 2 || area.width == 0 {
        return;
    }
    let slots = metrics::HISTORY;
    let missing = slots.saturating_sub(values.len());
    let steps = f32::from(area.height) * 8.0;
    for col in 0..area.width {
        let slot = usize::from(col) * slots / usize::from(area.width);
        let Some(value) = slot.checked_sub(missing).and_then(|i| values.get(i)) else { continue };
        // At least one step, so a quiet stretch still reads as a line.
        let level = ((value / scale).clamp(0.0, 1.0) * steps).round().max(1.0) as u16;
        let top = (level - 1) / 8;
        for row in 0..=top {
            let (symbol, style) = if row == top {
                (EIGHTHS[usize::from((level - 1) % 8)], Style::new().fg(color))
            } else {
                ("█", Style::new().fg(color).add_modifier(Modifier::DIM))
            };
            f.buffer_mut()[(area.x + col, area.bottom() - 1 - row)].set_symbol(symbol).set_style(style);
        }
    }
    if let Some(label) = label {
        f.render_widget(Paragraph::new(dim(label, p)), Rect { height: 1, width: area.width.min(4), ..area });
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::metrics::{Host, Usage};

    /// Every panel must survive any pane size: splits get tiny when the keyboard opens.
    #[test]
    fn panels_draw_at_any_size() {
        let s = Snapshot {
            host: Host { name: "box".to_owned(), ..Host::default() },
            cpu: 100.0,
            cores: vec![0.0, 50.0, 100.0],
            cpu_history: vec![0.0, 100.0],
            memory: Usage { used: 1, total: 2 },
            swap: Usage { used: 1, total: 2 },
            ..Snapshot::default()
        };
        let extra = Extra { rx: VecDeque::from([1.0]), ..Extra::default() };
        for panel in Panel::ALL {
            for (width, height) in [(1, 1), (3, 2), (52, 1), (52, 4), (52, 7), (52, 43), (200, 60)] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| draw(f, panel, &s, &extra, &Palette::ANSI)).unwrap();
            }
        }
    }
}

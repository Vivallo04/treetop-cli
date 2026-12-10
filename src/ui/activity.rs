//! Agent activity & health overlay (`a`): what agents (and you) did, plans
//! waiting for confirmation, and current findings.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::actions::{Actor, AuditEntry, ago};
use crate::app::ActivityView;
use crate::diagnose::Severity;
use crate::ui::theme::Theme;

fn mb(bytes: u64) -> String {
    format!("{} MB", bytes / (1024 * 1024))
}

fn entry_line<'a>(e: &AuditEntry, theme: &Theme) -> Line<'a> {
    let actor = match e.actor {
        Actor::Cli => "cli",
        Actor::Mcp => "mcp",
        Actor::Tui => "you",
    };
    let action = e.action.policy_name();
    let (verb, color) = if e.event == "planned" {
        ("planned ", theme.text_secondary)
    } else if e.event == "awaiting_approval" {
        ("awaiting", theme.heat_colors[3])
    } else if e.event == "approved" {
        ("approved", theme.status_ok)
    } else if e.event == "denied" {
        ("denied  ", theme.status_err)
    } else if e.failed > 0 && e.succeeded == 0 {
        ("FAILED  ", theme.status_err)
    } else {
        ("executed", theme.status_ok)
    };
    // A renice frees nothing: show the new niceness instead.
    let effect = match e.action {
        crate::actions::ActionKind::Renice(n) => format!("nice {n}"),
        _ => mb(e.memory_bytes),
    };
    let extra = match (e.event.as_str(), e.action) {
        ("executed", crate::actions::ActionKind::Renice(_)) => {
            format!("{}/{} ok, {effect}", e.succeeded, e.targets)
        }
        ("executed", _) => format!("{}/{} ok, {effect} freed", e.succeeded, e.targets),
        _ => format!("{} target(s), {effect}", e.targets),
    };
    Line::from(vec![
        Span::styled(
            format!(" {:>7} ", ago(e.ts_unix)),
            Style::default().fg(theme.text_secondary),
        ),
        Span::styled(
            format!("{actor:<3} "),
            Style::default().fg(theme.accent_mauve),
        ),
        Span::styled(format!("{verb} "), Style::default().fg(color)),
        Span::styled(
            format!("{action} {} [{}]  ", e.root_name, e.root_pid),
            Style::default().fg(theme.text_primary),
        ),
        Span::styled(extra, Style::default().fg(theme.text_secondary)),
    ])
}

fn heading<'a>(text: &str, theme: &Theme) -> Line<'a> {
    Line::from(Span::styled(
        format!(" {text}"),
        Style::default()
            .fg(theme.accent_mauve)
            .add_modifier(Modifier::BOLD),
    ))
}

pub fn render(frame: &mut Frame, area: Rect, view: &ActivityView, theme: &Theme) {
    // Small terminals: show fewer (oldest dropped first) recent actions
    // rather than cutting off the bottom of the overlay.
    let max_rows = area.height.saturating_sub(4) as usize;
    let mut recent = view.entries.len();
    let mut lines = build_lines(view, theme, recent);
    while lines.len() > max_rows && recent > 0 {
        recent -= 1;
        lines = build_lines(view, theme, recent);
    }
    draw(frame, area, lines, theme);
}

fn build_lines<'a>(view: &ActivityView, theme: &Theme, recent: usize) -> Vec<Line<'a>> {
    let mut lines: Vec<Line> = Vec::new();

    let (policy, color) = if view.agent_actions_enabled && view.tui_approval {
        (
            "agent actions ENABLED (plan -> approve here)",
            theme.status_ok,
        )
    } else if view.agent_actions_enabled {
        ("agent actions ENABLED (plan -> confirm)", theme.status_ok)
    } else {
        (
            "agent actions disabled (dry runs only)",
            theme.text_secondary,
        )
    };
    lines.push(Line::from(vec![
        Span::styled(" policy  ", Style::default().fg(theme.text_secondary)),
        Span::styled(policy, Style::default().fg(color)),
    ]));
    lines.push(Line::from(""));

    if !view.approvals.is_empty() {
        lines.push(heading(
            &format!("Awaiting your approval ({})", view.approvals.len()),
            theme,
        ));
        // Show five requests, scrolled so the selected one is always visible.
        let first = view.selected.saturating_sub(4);
        if first > 0 {
            lines.push(Line::from(Span::styled(
                format!("   … {first} newer above"),
                Style::default().fg(theme.text_secondary),
            )));
        }
        for (i, e) in view.approvals.iter().enumerate().skip(first).take(5) {
            let selected = i == view.selected;
            let mut line = entry_line(e, theme);
            line.spans.insert(
                0,
                Span::styled(
                    if selected { " ▶" } else { "  " },
                    Style::default()
                        .fg(theme.heat_colors[3])
                        .add_modifier(Modifier::BOLD),
                ),
            );
            if selected {
                line = line.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            lines.push(line);
            if let Some(exp) = e.expires_at_unix {
                let left = exp.saturating_sub(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs()),
                );
                let mut detail = format!("      expires in {}m{:02}s", left / 60, left % 60);
                if let Some(note) = e.notes.first() {
                    detail.push_str(" · ");
                    detail.push_str(note);
                }
                lines.push(Line::from(Span::styled(
                    detail,
                    Style::default().fg(theme.text_secondary),
                )));
            }
        }
        let below = view.approvals.len().saturating_sub(first + 5);
        if below > 0 {
            lines.push(Line::from(Span::styled(
                format!("   … {below} more below"),
                Style::default().fg(theme.text_secondary),
            )));
        }
        lines.push(Line::from(Span::styled(
            "   y approve · n deny · ↑↓ select",
            Style::default()
                .fg(theme.heat_colors[3])
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
    }

    lines.push(heading("Health", theme));
    if view.findings.is_empty() {
        lines.push(Line::from(Span::styled(
            "   no findings",
            Style::default().fg(theme.status_ok),
        )));
    }
    for f in view.findings.iter().take(5) {
        let (tag, color) = match f.severity {
            Severity::Critical => ("CRIT", theme.status_err),
            Severity::Warning => ("WARN", theme.status_err),
            _ => ("info", theme.text_secondary),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("   {tag} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(f.summary.clone(), Style::default().fg(theme.text_primary)),
        ]));
    }
    lines.push(Line::from(""));

    if !view.agents.is_empty() {
        lines.push(heading(
            &format!("Coding agents ({})", view.agents.len()),
            theme,
        ));
        for a in view.agents.iter().take(4) {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("   {:<18}", format!("{} [{}]", a.agent, a.root_pid)),
                    Style::default().fg(theme.text_primary),
                ),
                Span::styled(
                    format!(
                        " {:>3} procs  {:>9}  cpu {:>7}  {:>4.0}%",
                        a.process_count,
                        mb(a.memory_bytes),
                        crate::format::format_cpu_time(a.cpu_time_ms),
                        a.cpu_percent
                    ),
                    Style::default().fg(theme.text_secondary),
                ),
            ]));
        }
        lines.push(Line::from(""));
    }

    lines.push(heading("Awaiting confirmation", theme));
    if view.pending.is_empty() {
        lines.push(Line::from(Span::styled(
            "   none",
            Style::default().fg(theme.text_secondary),
        )));
    }
    for e in view.pending.iter().rev().take(3) {
        lines.push(entry_line(e, theme));
    }
    lines.push(Line::from(""));

    lines.push(heading("Recent actions", theme));
    if view.entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "   nothing recorded yet",
            Style::default().fg(theme.text_secondary),
        )));
    }
    for e in view.entries.iter().rev().take(recent) {
        lines.push(entry_line(e, theme));
    }
    let hidden = view.entries.len() - recent.min(view.entries.len());
    if hidden > 0 {
        lines.push(Line::from(Span::styled(
            format!("   … {hidden} older (treetop actions)"),
            Style::default().fg(theme.text_secondary),
        )));
    }
    if let Some(path) = &view.audit_path {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" log: {path}"),
            Style::default().fg(theme.text_secondary),
        )));
    }
    lines
}

fn draw(frame: &mut Frame, area: Rect, lines: Vec<Line>, theme: &Theme) {
    let longest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (longest + 3)
        .clamp(50, 110)
        .min(area.width.saturating_sub(2));
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let [vert] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    let [overlay] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(vert);

    frame.render_widget(Clear, overlay);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.overlay_border))
        .title(Span::styled(
            " Agent activity & health ",
            Style::default()
                .fg(theme.accent_mauve)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " a/Esc close · r refresh ",
            Style::default().fg(theme.text_secondary),
        ));
    let inner = block.inner(overlay);
    frame.render_widget(block, overlay);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.surface_bg)),
        inner,
    );
}

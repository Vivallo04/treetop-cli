use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph, Sparkline};

use crate::system::snapshot::SystemSnapshot;
use crate::ui::theme::{BorderStyle, ColorMode, Theme};

fn card_title(title: impl Into<String>, theme: &Theme) -> Span<'static> {
    Span::styled(
        title.into(),
        Style::default()
            .fg(theme.text_secondary)
            .add_modifier(Modifier::BOLD),
    )
}

fn card_block(
    title: impl Into<String>,
    theme: &Theme,
    border_style: BorderStyle,
) -> Block<'static> {
    let borders = if border_style.has_border() {
        Borders::ALL
    } else {
        Borders::NONE
    };
    Block::default()
        .borders(borders)
        .border_type(border_style.border_type())
        .border_style(Style::default().fg(theme.overlay_border))
        .title(card_title(title, theme))
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    frame: &mut Frame,
    area: Rect,
    snapshot: &SystemSnapshot,
    color_mode: ColorMode,
    theme: &Theme,
    border_style: BorderStyle,
    breadcrumbs: &[(u32, String)],
    cpu_history: &VecDeque<u64>,
    badges: &[&str],
) {
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Percentage(20),
            Constraint::Percentage(20),
            Constraint::Percentage(20),
        ])
        .split(area);

    render_branding(
        frame,
        chunks[0],
        snapshot,
        color_mode,
        theme,
        border_style,
        breadcrumbs,
        badges,
    );
    render_ram_gauge(frame, chunks[1], snapshot, theme, border_style);
    render_swap_gauge(frame, chunks[2], snapshot, theme, border_style);
    render_cpu_sparkline(frame, chunks[3], snapshot, theme, border_style, cpu_history);
}

#[allow(clippy::too_many_arguments)]
fn render_branding(
    frame: &mut Frame,
    area: Rect,
    snapshot: &SystemSnapshot,
    color_mode: ColorMode,
    theme: &Theme,
    border_style: BorderStyle,
    breadcrumbs: &[(u32, String)],
    badges: &[&str],
) {
    let block = card_block(" TREETOP ", theme, border_style);

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut spans = vec![Span::styled(
        " live ",
        Style::default()
            .fg(theme.header_accent_fg)
            .bg(theme.header_accent_bg)
            .add_modifier(Modifier::BOLD),
    )];

    for badge in badges {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!(" {badge} "),
            Style::default()
                .fg(theme.header_accent_fg)
                .bg(theme.accent_mauve)
                .add_modifier(Modifier::BOLD),
        ));
    }

    for (_, name) in breadcrumbs {
        spans.push(Span::styled(
            " > ",
            Style::default().fg(theme.text_secondary),
        ));
        spans.push(Span::styled(
            name.as_str(),
            Style::default()
                .fg(theme.accent_mauve)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Narrow terminals: drop the color-mode label first, then shorten the
    // process count, so what is shown is never clipped mid-word.
    let used: usize = spans.iter().map(|s| s.width()).sum();
    let procs = snapshot.process_tree.processes.len();
    let room = (inner.width as usize).saturating_sub(used);
    let mode = color_mode.label().to_string();
    let long_procs = format!("Procs: {procs}");
    let short_procs = format!("{procs}p");
    let dim = Style::default().fg(theme.text_secondary);
    if room >= 2 + mode.len() + 2 + long_procs.len() {
        spans.extend([
            Span::raw("  "),
            Span::styled(mode, dim),
            Span::raw("  "),
            Span::styled(long_procs, dim),
        ]);
    } else if room >= 2 + long_procs.len() {
        spans.extend([Span::raw("  "), Span::styled(long_procs, dim)]);
    } else if room > short_procs.len() {
        spans.extend([Span::raw(" "), Span::styled(short_procs, dim)]);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), inner);
}

/// First title that fits on the card's top border (between the corners).
fn fit_title(options: &[&str], area: Rect) -> String {
    let room = area.width.saturating_sub(2) as usize;
    options
        .iter()
        .find(|t| t.chars().count() <= room)
        .or(options.last())
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// Pick the most detailed gauge label that fits `width` cells, so narrow
/// terminals show a complete short label instead of a clipped long one.
fn fitting_gauge_label(used_mb: u64, total_mb: u64, ratio: f64, width: u16) -> String {
    let pct = ratio * 100.0;
    let candidates = [
        format!("{used_mb}/{total_mb} MB ({pct:.0}%)"),
        format!("{used_mb}/{total_mb} MB"),
        format!("{pct:.0}%"),
    ];
    let width = width as usize;
    candidates
        .iter()
        .find(|c| c.chars().count() <= width)
        .unwrap_or(&candidates[2])
        .clone()
}

fn render_ram_gauge(
    frame: &mut Frame,
    area: Rect,
    snapshot: &SystemSnapshot,
    theme: &Theme,
    border_style: BorderStyle,
) {
    let ram_used_mb = snapshot.memory_used / 1_048_576;
    let ram_total_mb = snapshot.memory_total / 1_048_576;
    let ram_ratio = if snapshot.memory_total > 0 {
        (snapshot.memory_used as f64 / snapshot.memory_total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let ram_block = card_block(
        fit_title(&[" RAM Usage ", " RAM "], area),
        theme,
        border_style,
    );
    let label = fitting_gauge_label(
        ram_used_mb,
        ram_total_mb,
        ram_ratio,
        ram_block.inner(area).width,
    );

    let gauge = Gauge::default()
        .block(ram_block)
        .gauge_style(
            Style::default()
                .fg(theme.gauge_filled)
                .bg(theme.gauge_unfilled),
        )
        .ratio(ram_ratio)
        .label(label);

    frame.render_widget(gauge, area);
}

fn render_swap_gauge(
    frame: &mut Frame,
    area: Rect,
    snapshot: &SystemSnapshot,
    theme: &Theme,
    border_style: BorderStyle,
) {
    let swap_used_mb = snapshot.swap_used / 1_048_576;
    let swap_total_mb = snapshot.swap_total / 1_048_576;
    let swap_ratio = if snapshot.swap_total > 0 {
        (snapshot.swap_used as f64 / snapshot.swap_total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let swap_block = card_block(
        fit_title(&[" SWAP Usage ", " SWAP "], area),
        theme,
        border_style,
    );

    let label = if snapshot.swap_total > 0 {
        fitting_gauge_label(
            swap_used_mb,
            swap_total_mb,
            swap_ratio,
            swap_block.inner(area).width,
        )
    } else {
        "N/A".to_string()
    };

    let gauge = Gauge::default()
        .block(swap_block)
        .gauge_style(
            Style::default()
                .fg(theme.gauge_filled)
                .bg(theme.gauge_unfilled),
        )
        .ratio(swap_ratio)
        .label(label);

    frame.render_widget(gauge, area);
}

fn render_cpu_sparkline(
    frame: &mut Frame,
    area: Rect,
    snapshot: &SystemSnapshot,
    theme: &Theme,
    border_style: BorderStyle,
    cpu_history: &VecDeque<u64>,
) {
    let pct = snapshot.cpu_usage_percent;
    let cpu_block = card_block(
        fit_title(
            &[
                &format!(" CPU Activity {pct:.0}% "),
                &format!(" CPU {pct:.0}% "),
                " CPU ",
            ],
            area,
        ),
        theme,
        border_style,
    );

    let cpu_data: Vec<u64> = cpu_history.iter().copied().collect();
    let sparkline = Sparkline::default()
        .block(cpu_block)
        .data(&cpu_data)
        .max(10000)
        .style(Style::default().fg(theme.sparkline_color));

    frame.render_widget(sparkline, area);
}

#[cfg(test)]
mod gauge_label_tests {
    use super::fitting_gauge_label;

    #[test]
    fn full_label_when_wide() {
        assert_eq!(
            fitting_gauge_label(452, 16087, 0.028, 40),
            "452/16087 MB (3%)"
        );
    }

    #[test]
    fn drops_percent_when_narrow() {
        assert_eq!(fitting_gauge_label(452, 16087, 0.028, 14), "452/16087 MB");
    }

    #[test]
    fn percent_only_when_very_narrow() {
        assert_eq!(fitting_gauge_label(452, 16087, 0.028, 8), "3%");
    }
}

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::InputMode;
use crate::ui::theme::Theme;

#[allow(clippy::too_many_arguments)]
pub fn render(
    frame: &mut Frame,
    area: Rect,
    input_mode: InputMode,
    filter_text: &str,
    status_message: Option<&(String, std::time::Instant)>,
    theme: &Theme,
    is_zoomed: bool,
    next_view: &str,
    approvals: usize,
) {
    let bg_style = Style::default().bg(theme.statusbar_bg);

    // Status message takes priority
    if let Some((msg, _)) = status_message {
        let color = if ["Sent", "Killed", "Size by", "Niced"]
            .iter()
            .any(|p| msg.starts_with(p))
        {
            theme.status_ok
        } else {
            theme.status_err
        };
        let line = Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(line).style(bg_style), area);
        return;
    }

    let approval_label = format!(
        "\u{26a0} {approvals} approval{}",
        if approvals == 1 { "" } else { "s" }
    );
    let line = match input_mode {
        InputMode::Filter => {
            let mut spans = vec![
                Span::styled(
                    " / ",
                    Style::default()
                        .fg(theme.pill_key_fg)
                        .bg(theme.pill_key_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" {filter_text}"),
                    Style::default().fg(theme.pill_desc_fg),
                ),
                Span::styled("\u{2588}", Style::default().fg(theme.pill_key_bg)),
            ];
            spans.extend(pill_spans("Esc", "Cancel", theme));
            spans.extend(pill_spans("Enter", "Apply", theme));
            Line::from(spans)
        }
        InputMode::Normal if !filter_text.is_empty() => {
            let mut spans = vec![
                Span::styled(
                    " Filter: ",
                    Style::default()
                        .fg(theme.pill_key_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(filter_text, Style::default().fg(theme.pill_desc_fg)),
            ];
            spans.extend(pill_spans("Esc", "Clear", theme));
            spans.extend(pill_spans("/", "Edit", theme));
            Line::from(spans)
        }
        InputMode::Normal => {
            // (key, description, priority): lower priority numbers survive
            // longer when the terminal is too narrow for every hint.
            let mut pills: Vec<(&str, &str, u8)> = Vec::new();
            if approvals > 0 {
                // Agents are waiting on you: this pill outlives every other.
                pills.push(("a", &approval_label, 0));
            }
            pills.extend([("q", "Quit", 0), ("/", "Filter", 2), ("Enter", "Zoom", 4)]);
            if is_zoomed {
                pills.push(("Esc", "Back", 1));
            }
            pills.extend([
                ("k", "Kill", 5),
                ("g", next_view, 3),
                ("m", "Size", 7),
                ("a", "Agents", 5),
                ("d", "Detail", 6),
                ("c", "Color", 8),
                ("t", "Theme", 9),
                ("s", "Sort", 7),
                ("?", "Help", 1),
                ("\u{2190}\u{2193}\u{2191}\u{2192}", "Nav", 10),
            ]);
            let width = area.width as usize;
            let pill_width = |k: &str, d: &str| k.chars().count() + d.chars().count() + 4;
            while pills.len() > 1
                && pills
                    .iter()
                    .map(|(k, d, _)| pill_width(k, d))
                    .sum::<usize>()
                    > width
            {
                let drop = pills
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, p)| p.2)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                pills.remove(drop);
            }
            let mut spans = Vec::new();
            for (k, d, _) in pills {
                spans.extend(pill_spans(k, d, theme));
            }
            Line::from(spans)
        }
        InputMode::Help => {
            let mut spans = Vec::new();
            spans.extend(pill_spans("?", "Close Help", theme));
            spans.extend(pill_spans("Esc", "Close Help", theme));
            Line::from(spans)
        }
        InputMode::Activity => {
            let mut spans = Vec::new();
            spans.extend(pill_spans("a", "Close", theme));
            spans.extend(pill_spans("Esc", "Close", theme));
            spans.extend(pill_spans("r", "Refresh", theme));
            Line::from(spans)
        }
    };

    frame.render_widget(Paragraph::new(line).style(bg_style), area);
}

fn pill_spans<'a>(key: &'a str, desc: &'a str, theme: &Theme) -> Vec<Span<'a>> {
    vec![
        Span::raw(" "),
        Span::styled(
            format!(" {key} "),
            Style::default()
                .fg(theme.pill_key_fg)
                .bg(theme.pill_key_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {desc}"),
            Style::default().fg(theme.pill_desc_fg).bg(theme.surface_bg),
        ),
    ]
}

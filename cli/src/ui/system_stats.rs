use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
    Frame,
};

use crate::app::App;
use crate::theme::ThemeColors;

use super::utils::color_for_value;

const BYTES_PER_GIB: f64 = 1_073_741_824.0;

pub fn render(frame: &mut Frame, area: Rect, app: &App, theme: &ThemeColors) {
    let bg = theme.bg_color(app.config.user_config.transparent_background);
    let total_cores = (app.system_info.p_cores + app.system_info.e_cores).max(1) as f32;

    let load_color = if app.system_stats.is_warmed_up() {
        color_for_value(
            app.system_stats.load_one(),
            total_cores * 0.7,
            total_cores * 1.2,
            theme,
        )
    } else {
        theme.muted
    };

    let memory_color = memory_pressure_color(app, theme);

    // Highlight System border by the worse severity between CPU load and memory pressure.
    let border_color = if !app.system_stats.is_warmed_up() {
        theme.muted
    } else if memory_color == theme.danger || load_color == theme.danger {
        theme.danger
    } else if memory_color == theme.warning || load_color == theme.warning {
        theme.warning
    } else {
        theme.success
    };

    let block = Block::default()
        .title(Span::styled(" System ", Style::default().fg(border_color)))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(bg));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(17),
            Constraint::Percentage(29),
            Constraint::Percentage(36),
            Constraint::Percentage(18),
        ])
        .split(inner);

    let (cpu_text, load_text, memory_text, uptime_text) = if app.system_stats.is_warmed_up() {
        let memory_text = format_memory_with_pressure(
            app.system_stats.memory_used_bytes(),
            app.system_stats.memory_total_bytes(),
            app.system_stats.memory_pressure_percent(),
            chunks[2].width,
        );
        (
            format!("{:.0}%", app.system_stats.cpu_usage_percent()),
            app.system_stats.load_formatted(),
            memory_text,
            app.system_stats.uptime_formatted(),
        )
    } else {
        (
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
        )
    };

    let cpu_color = if app.system_stats.is_warmed_up() {
        color_for_value(app.system_stats.cpu_usage_percent(), 60.0, 80.0, theme)
    } else {
        theme.muted
    };

    let cpu = Paragraph::new(Line::from(vec![
        Span::styled("CPU: ", theme.muted_style()),
        Span::styled(
            cpu_text,
            Style::default().fg(cpu_color).add_modifier(Modifier::BOLD),
        ),
    ]))
    .centered();

    let load = Paragraph::new(Line::from(vec![
        Span::styled("Load: ", theme.muted_style()),
        Span::styled(
            load_text,
            Style::default().fg(load_color).add_modifier(Modifier::BOLD),
        ),
    ]))
    .centered();

    let mem_spans = if app.system_stats.is_warmed_up() {
        vec![
            Span::styled("Mem: ", theme.muted_style()),
            Span::styled("● ", Style::default().fg(memory_color)),
            Span::styled(
                memory_text,
                Style::default()
                    .fg(memory_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]
    } else {
        vec![
            Span::styled("Mem: ", theme.muted_style()),
            Span::styled(memory_text, theme.muted_style()),
        ]
    };
    let memory = Paragraph::new(Line::from(mem_spans)).centered();

    let uptime = Paragraph::new(Line::from(vec![
        Span::styled("Up: ", theme.muted_style()),
        Span::styled(uptime_text, theme.fg_style().add_modifier(Modifier::BOLD)),
    ]))
    .centered();

    let v_center = |chunk: Rect| {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .split(chunk)[1]
    };

    frame.render_widget(cpu, v_center(chunks[0]));
    frame.render_widget(load, v_center(chunks[1]));
    frame.render_widget(memory, v_center(chunks[2]));
    frame.render_widget(uptime, v_center(chunks[3]));
}

/// Return Activity Monitor-aligned green/yellow/red color from kernel memory pressure.
/// Falls back to used-memory percentage on platforms without kernel pressure telemetry.
fn memory_pressure_color(app: &App, theme: &ThemeColors) -> Color {
    if !app.system_stats.is_warmed_up() {
        return theme.muted;
    }

    if let Some(level) = app.system_stats.memory_pressure_level() {
        return match level {
            0 => theme.success,
            1 => theme.warning,
            _ => theme.danger,
        };
    }

    let used = app.system_stats.memory_used_gb();
    let total = app.system_stats.memory_total_gb();
    let percent = if total > 0.0 {
        (used / total * 100.0) as f32
    } else {
        0.0
    };
    color_for_value(percent, 60.0, 80.0, theme)
}

fn format_memory_with_pressure(
    used_bytes: u64,
    total_bytes: u64,
    pressure_percent: Option<u8>,
    avail_width: u16,
) -> String {
    let used_gib = used_bytes as f64 / BYTES_PER_GIB;
    let total_gib = total_bytes as f64 / BYTES_PER_GIB;
    let total_str = if (total_gib - total_gib.round()).abs() < 0.05 {
        format!("{:.0}", total_gib.round())
    } else {
        format!("{:.1}", total_gib)
    };

    let base = format!("{:.1}/{}G", used_gib, total_str);
    if let Some(pct) = pressure_percent {
        // Reserve 7 chars for "Mem: ● " prefix
        let with_pct = format!("{base} ({pct}%)");
        if avail_width as usize >= with_pct.len() + 8 {
            return with_pct;
        }
    }
    base
}

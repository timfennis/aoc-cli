//! The watch screen: a title bar with the run status, an info line, the output and a key help footer

use super::process::{Limiter, NICENESS};
use super::{
    App, InputMode, Outcome, Output, Severity, StopReason, fmt_bytes, fmt_duration, fmt_running,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::time::Instant;
use unicode_width::UnicodeWidthChar;

/// Columns before each output row, used to mark lines that changed since the last run
const GUTTER: usize = 2;

/// Draws the screen and returns the size of the output area (text columns, rows)
pub fn draw(frame: &mut Frame, app: &App) -> (usize, usize) {
    let [title, info, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_title(frame, title, app);
    draw_info(frame, info, app);
    let view = draw_body(frame, body, app);
    draw_footer(frame, footer, app, &view);
    (view.text_width, view.height)
}

fn draw_title(frame: &mut Frame, area: Rect, app: &App) {
    let mode = match app.mode {
        InputMode::Puzzle => Span::styled(" puzzle input ", Style::new().black().on_cyan()),
        InputMode::Example => Span::styled(" example input ", Style::new().black().on_magenta()),
    };
    let left = Line::from(vec![
        Span::styled(" aoc watch ", Style::new().bold().reversed()),
        Span::styled(
            format!(" {} day {} ", app.puzzle.year, app.puzzle.day),
            Style::new().bold(),
        ),
        mode,
    ]);
    let status = status_line(app);

    let [left_area, status_area] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(status.width() as u16),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new(left), left_area);
    frame.render_widget(Paragraph::new(status), status_area);
}

fn status_line(app: &App) -> Line<'static> {
    let Some(run) = &app.current else {
        return if app.waiting_for_solution {
            Line::from(" ○ waiting for the solution file ".dim())
        } else {
            Line::default()
        };
    };

    let elapsed = run.elapsed(Instant::now());
    let Some(outcome) = run.outcome(app.limiter) else {
        let text = if run.stop.is_some() {
            format!(" ● stopping {} ", fmt_running(elapsed))
        } else {
            format!(" ● running {} ", fmt_running(elapsed))
        };
        return Line::from(Span::styled(text, Style::new().yellow().bold()));
    };

    let (icon, color) = match outcome {
        Outcome::Success => ("✓", Color::Green),
        Outcome::Stopped(StopReason::User | StopReason::Restart) => ("■", Color::Gray),
        _ => ("✗", Color::Red),
    };
    let mut spans = vec![Span::styled(
        format!(" {icon} {} ", outcome.describe(elapsed, app.limiter)),
        Style::new().fg(color).bold(),
    )];
    if let Some(peak) = run.exit.as_ref().and_then(|exit| exit.peak_rss) {
        spans.push(format!("· peak {} ", fmt_bytes(peak)).dim());
    }
    Line::from(spans)
}

fn draw_info(frame: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![
        match app.limiter {
            Limiter::Cgroup(bytes) => format!(" memory limit {} (cgroup)", fmt_bytes(bytes)),
            Limiter::Rlimit(bytes) => {
                format!(" memory limit {} (address space)", fmt_bytes(bytes))
            }
            Limiter::Unlimited => " no memory limit".to_owned(),
        }
        .dim(),
        format!(" · nice {NICENESS}").dim(),
    ];
    if let Some(timeout) = app.timeout {
        spans.push(format!(" · timeout {}", fmt_duration(timeout)).dim());
    }

    let warn = Style::new().yellow();
    if let Some(warning) = &app.limit_warning {
        spans.push(Span::styled(format!("  ⚠ {warning}"), warn));
    }
    if app.waiting_for_solution {
        spans.push(Span::styled(
            format!("  ⚠ waiting for {}", app.rel(&app.solution)),
            warn,
        ));
    }
    if let Some(run) = &app.current {
        if run.input_missing {
            let path = match run.mode {
                InputMode::Puzzle => &app.input,
                InputMode::Example => &app.example,
            };
            spans.push(Span::styled(
                format!("  ⚠ {} not found, stdin is empty", app.rel(path)),
                warn,
            ));
        }
        if run.finished() && run.stop.is_none() {
            match run.changed_lines() {
                Some(0) => spans.push("  · output unchanged".dim()),
                Some(1) => spans.push(Span::styled("  · 1 line changed", Style::new().green())),
                Some(n) => {
                    spans.push(Span::styled(
                        format!("  · {n} lines changed"),
                        Style::new().green(),
                    ));
                }
                None => {}
            }
        }
    }

    let message = app.message.as_ref().map_or_else(Line::default, |message| {
        let style = match message.severity {
            Severity::Info => Style::new().cyan(),
            Severity::Warning => Style::new().yellow(),
            Severity::Error => Style::new().red().bold(),
        };
        Line::from(Span::styled(format!("  {} ", message.text), style))
    });

    let [left_area, message_area] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(message.width() as u16),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new(Line::from(spans)), left_area);
    frame.render_widget(Paragraph::new(message), message_area);
}

struct BodyView {
    text_width: usize,
    height: usize,
    rows_below: usize,
    dropped: usize,
}

fn draw_body(frame: &mut Frame, area: Rect, app: &App) -> BodyView {
    let text_width = (area.width as usize).saturating_sub(GUTTER).max(1);
    let height = area.height as usize;
    let mut view = BodyView {
        text_width,
        height,
        rows_below: 0,
        dropped: 0,
    };

    let Some((run, dimmed)) = app.shown() else {
        let text = if app.waiting_for_solution {
            format!(
                "waiting for {} to be created (`aoc init {} -y {}`)",
                app.rel(&app.solution),
                app.puzzle.day,
                app.puzzle.year
            )
        } else {
            "no output yet".to_owned()
        };
        let [_, middle, _] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        frame.render_widget(Paragraph::new(text.dim()).centered(), middle);
        return view;
    };

    let total = total_rows(&run.output, text_width);
    let max_top = total.saturating_sub(height);
    let top = app.scroll.map_or(max_top, |top| top.min(max_top));
    view.rows_below = total.saturating_sub(top + height);
    view.dropped = run.output.dropped;

    let marker = Style::new().green();
    let mut rows = Vec::with_capacity(height);
    let mut row_index = 0;
    'lines: for (offset, line) in run.output.lines.iter().enumerate() {
        let changed = !dimmed && run.is_changed(run.output.dropped + offset);
        let style = match (dimmed, changed) {
            (true, _) => Style::new().dark_gray(),
            (false, true) => Style::new().bold(),
            (false, false) => Style::new(),
        };
        for (part, text) in Rows::new(line, text_width).enumerate() {
            if row_index >= top {
                let gutter = match (changed, part) {
                    (true, 0) => "▌ ",
                    (true, _) => "▏ ",
                    (false, _) => "  ",
                };
                rows.push(Line::from(vec![
                    Span::styled(gutter, marker),
                    Span::styled(text, style),
                ]));
                if rows.len() == height {
                    break 'lines;
                }
            }
            row_index += 1;
        }
    }

    frame.render_widget(Paragraph::new(rows), area);
    view
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, view: &BodyView) {
    let toggle = match app.mode {
        InputMode::Puzzle => "example",
        InputMode::Example => "puzzle input",
    };
    let keys = [
        ("r", "rerun"),
        ("x", "stop"),
        ("e", toggle),
        ("c", "copy answer"),
        ("C", "copy line"),
        ("j/k", "scroll"),
        ("q", "quit"),
    ];
    let mut spans = vec![Span::raw(" ")];
    for (key, action) in keys {
        spans.push(Span::styled(key, Style::new().bold()));
        spans.push(format!(" {action}  ").dim());
    }

    let mut notes = Vec::new();
    if view.dropped > 0 {
        notes.push(format!("{} earlier lines dropped", view.dropped).dim());
    }
    if view.rows_below > 0 {
        notes.push(Span::styled(
            format!("  ▼ {} more rows, G to follow ", view.rows_below),
            Style::new().yellow(),
        ));
    }
    let notes = Line::from(notes);

    let [keys_area, notes_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(notes.width() as u16)])
            .areas(area);
    frame.render_widget(Paragraph::new(Line::from(spans)), keys_area);
    frame.render_widget(Paragraph::new(notes), notes_area);
}

/// Number of screen rows the output takes up when wrapped to `width` columns
pub fn total_rows(output: &Output, width: usize) -> usize {
    output
        .lines
        .iter()
        .map(|line| Rows::new(line, width).count())
        .sum()
}

/// Splits a line into rows of at most `width` display columns. An empty line is one empty row.
struct Rows<'a> {
    rest: Option<&'a str>,
    width: usize,
}

impl<'a> Rows<'a> {
    fn new(line: &'a str, width: usize) -> Self {
        Self {
            rest: Some(line),
            width,
        }
    }
}

impl<'a> Iterator for Rows<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let rest = self.rest?;
        let mut column = 0;
        for (index, c) in rest.char_indices() {
            column += c.width().unwrap_or(0);
            // Always take at least one character so a too-wide character can't stall us
            if column > self.width && index > 0 {
                let (row, remainder) = rest.split_at(index);
                self.rest = Some(remainder);
                return Some(row);
            }
        }
        self.rest = None;
        Some(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::Rows;

    fn rows(line: &str, width: usize) -> Vec<&str> {
        Rows::new(line, width).collect()
    }

    #[test]
    fn wraps_lines_by_display_width() {
        assert_eq!(rows("", 4), [""]);
        assert_eq!(rows("abcd", 4), ["abcd"]);
        assert_eq!(rows("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        // Wide characters take two columns
        assert_eq!(rows("日本語", 4), ["日本", "語"]);
        assert_eq!(rows("日本", 1), ["日", "本"]);
    }
}

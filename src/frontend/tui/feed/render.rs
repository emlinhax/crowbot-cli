//! How each kind of block looks: the user's band, the reply under its mark, thinking, cards and
//! errors.

use super::{Block, Decor};
use crate::api::error::Entry as ErrorEntry;
use crate::conversation::error::ErrorInfo;
use crate::conversation::message::ToolResult;
use crate::frontend::tui::calls::{self, State};
use crate::frontend::tui::{ui, welcome};
use crate::text::markdown;
use crate::text::styled::{Line, Style};
use crate::text::template::fill;

pub fn render(block: &Block, open: bool, width: usize, decor: Decor) -> Vec<Line> {
    match block {
        Block::Welcome(info) => welcome::render(info, width),
        Block::User(text) => user_lines(text, width),
        Block::Reply { md, first } => reply_lines(md, *first, width),
        Block::Markdown(md) => markdown::render(md, width),
        Block::Notice { text, role, more } => {
            notice_lines(text, role, more.as_deref(), open, width)
        }
        Block::Tool {
            arguments, result, ..
        } => tool_lines(arguments, result, open, width, decor),
        Block::Thinking { text, secs } => {
            let words = &ui::get().thinking;
            let header = match secs {
                Some(secs) => fill(&words.done, &[("secs", &secs.to_string())]),
                None => words.untimed.clone(),
            };
            let mark = if open { &words.open } else { &words.closed };
            let mut lines = thinking_lines(mark, &header, text, width);
            if !open {
                lines.truncate(1);
            }
            lines
        }
        Block::Error(error) => error_lines(error, width),
    }
}

/// A tool card, behind its depth/batch gutter. An open `task` shows only its header — its
/// subagent's cards follow it as indented child entries.
fn tool_lines(
    arguments: &str,
    result: &ToolResult,
    open: bool,
    width: usize,
    decor: Decor,
) -> Vec<Line> {
    let cols = decor.cols();
    let inner = width.saturating_sub(cols * 2);
    let card = if open && result.name == "task" {
        let state = if result.is_error {
            State::Failed
        } else {
            State::Done
        };
        vec![calls::header(&result.name, arguments, state).truncate(inner)]
    } else {
        calls::finished(&result.name, arguments, result, inner)
    };
    if cols == 0 {
        return card;
    }
    let rail = Line::styled("│ ".repeat(cols), Style::fg("muted").decor());
    card.into_iter()
        .map(|line| {
            let mut out = rail.clone();
            out.extend(line);
            out
        })
        .collect()
}

/// A notice; one with `more` to it is marked as what opens, and shows that under a gutter.
fn notice_lines(text: &str, role: &str, more: Option<&str>, open: bool, width: usize) -> Vec<Line> {
    let Some(more) = more else {
        return Line::styled(text, Style::fg(role)).wrap(width, &Line::default());
    };
    let marks = &ui::get().thinking;
    let mark = if open { &marks.open } else { &marks.closed };
    let mark = Line::styled(format!("{mark} "), Style::fg(role).decor());
    let mut line = mark.clone();
    line.push(text, Style::fg(role));
    let mut lines = line.wrap(width, &Line::plain(" ".repeat(mark.width())));
    if open {
        lines.extend(behind_gutter(more, &Style::fg("muted"), width));
    }
    lines
}

/// A thinking header, then the text under a gutter.
pub fn thinking_lines(mark: &str, header: &str, text: &str, width: usize) -> Vec<Line> {
    let header = Line::styled(format!("{mark} {header}"), Style::fg("muted"));
    let mut lines = vec![header.truncate(width)];
    let style = Style::fg("reasoning").italic();
    lines.extend(behind_gutter(text, &style, width));
    lines
}

fn behind_gutter(text: &str, style: &Style, width: usize) -> Vec<Line> {
    let gutter = Line::styled(&ui::get().thinking.gutter, Style::fg("muted").decor());
    let lines = text.trim().lines().flat_map(|raw| {
        let mut line = gutter.clone();
        line.push(raw, style.clone());
        line.wrap(width, &gutter)
    });
    lines.collect()
}

/// The user's message on a full-width band, a blank band row above and below it, and the mark
/// down its left edge.
fn user_lines(text: &str, width: usize) -> Vec<Line> {
    let band = Style::fg("user_text").on("user_band");
    let mark = Line::styled(
        &ui::get().user_mark,
        Style::fg("user").on("user_band").decor(),
    );
    let mut lines = vec![mark.clone()];
    for raw in text.lines() {
        let mut line = mark.clone();
        line.push(raw, band.clone());
        lines.extend(line.wrap(width, &mark));
    }
    lines.push(mark);
    lines.into_iter().map(|l| l.padded(width, &band)).collect()
}

/// The model's prose under a hanging indent, marked where a stretch of it starts.
pub fn reply_lines(md: &str, first: bool, width: usize) -> Vec<Line> {
    let mark = Line::styled(&ui::get().reply_mark, Style::fg("reply").bold().decor());
    let indent = Line::plain(" ".repeat(mark.width())).decor();
    let mut unmarked = first;
    markdown::render(md, width.saturating_sub(indent.width()))
        .into_iter()
        .map(|line| {
            if line.spans.is_empty() {
                return line;
            }
            let mut out = if std::mem::take(&mut unmarked) {
                mark.clone()
            } else {
                indent.clone()
            };
            out.extend(line);
            out
        })
        .collect()
}

fn error_lines(error: &ErrorInfo, width: usize) -> Vec<Line> {
    let entry = ErrorEntry::of(error);
    let mut lines = vec![Line::styled(
        format!("{} {}", ui::get().marks.done, entry.title),
        Style::fg("error").bold(),
    )];
    let indent = Line::plain("  ").decor();
    let mut detail = indent.clone();
    detail.push(&error.message, Style::default().dim());
    lines.extend(detail.wrap(width, &indent));
    if let Some(hint) = entry.hint() {
        let mut line = indent.clone();
        line.push(hint, Style::fg("muted"));
        lines.extend(line.wrap(width, &indent));
    }
    if let Some(id) = &error.request_id {
        let mut line = indent.clone();
        line.push(
            fill(&ui::get().text.request, &[("id", id)]),
            Style::fg("muted"),
        );
        lines.push(line);
    }
    lines
}

//! The one rounded box every floating card is drawn in: prompt cards and the command popup.

use crate::frontend::tui::ui;
use crate::text::styled::{Line, Style};

/// A box's borders and the space inside them take this many cells across.
const EDGES: usize = 4;

/// The cells inside a box `width` wide.
pub fn inner(width: usize) -> usize {
    width.saturating_sub(EDGES)
}

/// How wide a box must be to hold `inner` cells.
pub fn outer(inner: usize) -> usize {
    inner + EDGES
}

/// The muted hint row under a card.
pub fn hint(text: &str, width: usize) -> Line {
    Line::styled(format!(" {text}"), Style::fg("muted")).truncate(width)
}

/// `title` on the top edge, `body` padded to the inner width, all within `width` cells.
pub fn boxed(title: Line, body: &[Line], width: usize) -> Vec<Line> {
    let marks = &ui::get().marks;
    let border = Style::fg("muted").decor();
    let inner = inner(width);
    let mut lines = Vec::with_capacity(body.len() + 2);
    let mut top = Line::styled(format!("{} ", marks.top_left), border.clone());
    top.extend(title);
    top = top.truncate(width.saturating_sub(2));
    top.push(" ", border.clone());
    let fill = width.saturating_sub(top.width() + 1);
    top.push(
        format!("{}{}", marks.rule.repeat(fill), marks.top_right),
        border.clone(),
    );
    lines.push(top);
    for row in body {
        let mut line = Line::styled(format!("{} ", marks.side), border.clone());
        line.extend(row.truncate(inner).padded(inner, &Style::default()));
        line.push(format!(" {}", marks.side), border.clone());
        lines.push(line);
    }
    let bottom = marks.rule.repeat(width.saturating_sub(2));
    lines.push(Line::styled(
        format!("{}{bottom}{}", marks.bottom_left, marks.bottom_right),
        border,
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_is_exactly_the_width() {
        let body = [
            Line::plain("short"),
            Line::plain("a row far too long to fit inside the box"),
        ];
        let lines = boxed(Line::plain("title"), &body, 24);
        let text: Vec<String> = lines.iter().map(Line::text).collect();
        assert_eq!(text[0], format!("╭ title {}╮", "─".repeat(15)));
        assert_eq!(text[1], "│ short                │");
        assert!(text[2].ends_with("… │"), "{}", text[2]);
        assert_eq!(text[3], format!("╰{}╯", "─".repeat(22)));
        assert!(lines.iter().all(|l| l.width() == 24));
    }
}

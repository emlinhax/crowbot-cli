//! Marking text with the left button, as a terminal's own selection does: a drag marks the cells
//! from where it started to where the pointer is, row by row, and letting go copies them. It
//! stands in for the terminal's, which the mouse reports take away.

use std::time::Instant;

use unicode_segmentation::UnicodeSegmentation;

use crate::config::limits;
use crate::frontend::tui::feed::Feed;
use crate::frontend::tui::layout::Frame;
use crate::text::styled::{self, Line};

/// A cell, zero-based: on the screen, or in the part of it a mark is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cell {
    pub row: usize,
    pub column: usize,
}

/// What a mark is in, and stays in wherever the pointer goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    /// The conversation, its rows counted from its start: a mark stays on its text while that
    /// scrolls and grows.
    Feed,
    /// What is under it or floats over it, by the rows of the screen.
    Around,
}

#[derive(Debug)]
enum State {
    /// The button is down, the pointer over this cell of the screen; when it last scrolled.
    Held { over: Cell, scrolled: Instant },
    /// Let go, over this text.
    Done(String),
}

#[derive(Debug)]
pub struct Selection {
    part: Part,
    from: Cell,
    to: Cell,
    state: State,
}

impl Selection {
    /// The button went down on `at`, a cell of the screen showing `frame`.
    pub fn start(at: Cell, frame: &Frame, now: Instant) -> Self {
        let part = match at.row < frame.feed {
            true => Part::Feed,
            false => Part::Around,
        };
        let from = part.cell(at, frame);
        Self {
            part,
            from,
            to: from,
            state: State::Held {
                over: at,
                scrolled: now,
            },
        }
    }

    /// The pointer moved to `at` with the button down.
    pub fn extend(&mut self, at: Cell, frame: &Frame) {
        if let State::Held { over, .. } = &mut self.state {
            *over = at;
            self.to = self.part.cell(at, frame);
        }
    }

    /// Keeps up with a new `frame`: one held goes on to what is under the pointer now. `false`
    /// when the text it was let go over is no longer there.
    pub fn follow(&mut self, frame: &Frame, feed: &Feed) -> bool {
        match &self.state {
            State::Held { over, .. } => {
                self.to = self.part.cell(*over, frame);
                true
            }
            State::Done(text) => *text == self.covered(frame, feed),
        }
    }

    /// The rows to scroll by at `now`: held at the top or bottom of the conversation, it goes
    /// on past it.
    pub fn scroll(&mut self, frame: &Frame, now: Instant) -> isize {
        let pace = limits::get().tui.drag_scroll_ms.ms();
        let one_row = self.from.row == self.to.row;
        match (&mut self.state, self.part) {
            (State::Held { over, scrolled }, Part::Feed) if now >= *scrolled + pace => {
                let by = match over.row {
                    // Along the top row it may only be marking that row.
                    0 if !one_row => -1,
                    row if row >= frame.feed => 1,
                    _ => return 0,
                };
                *scrolled = now;
                by
            }
            _ => 0,
        }
    }

    /// Whether the button is still down.
    pub fn held(&self) -> bool {
        matches!(self.state, State::Held { .. })
    }

    /// Whether it is no more than the cell it started on.
    pub fn is_click(&self) -> bool {
        self.from == self.to
    }

    /// The button went up: the text it covers, if any.
    pub fn let_go(&mut self, frame: &Frame, feed: &Feed) -> Option<&str> {
        self.state = State::Done(self.covered(frame, feed));
        self.text()
    }

    /// What it was let go over.
    pub fn text(&self) -> Option<&str> {
        match &self.state {
            State::Done(text) if !text.is_empty() => Some(text),
            _ => None,
        }
    }

    /// Its first and last cell, both included.
    fn ends(&self) -> (Cell, Cell) {
        (self.from.min(self.to), self.from.max(self.to))
    }

    /// The columns of `row` it covers, both ends included.
    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (first, last) = self.ends();
        if row < first.row || row > last.row {
            return None;
        }
        let start = if row == first.row { first.column } else { 0 };
        let end = if row == last.row {
            last.column
        } else {
            usize::MAX
        };
        Some((start, end))
    }

    /// Shows the cells it copies reversed in `rows`, those of `frame`.
    pub fn paint(&self, frame: &Frame, rows: &mut [Line]) {
        for (i, row) in rows.iter_mut().enumerate() {
            let at = match (self.part, i < frame.feed) {
                (Part::Feed, true) => frame.top + i,
                (Part::Around, false) => i,
                _ => continue,
            };
            if let Some(range) = self.columns(at) {
                *row = painted(row, range);
            }
        }
    }

    /// The covered text, as it was before it was wrapped and put behind indents and borders, each
    /// line without the spaces that end it.
    fn covered(&self, frame: &Frame, feed: &Feed) -> String {
        let (first, last) = self.ends();
        let rows: Vec<Line> = match self.part {
            Part::Feed => {
                let rows = feed.rows(first.row, last.row + 1);
                rows.into_iter().map(|(row, _)| row).collect()
            }
            Part::Around => {
                let rows = frame.rows.iter().skip(first.row);
                rows.take(last.row + 1 - first.row).cloned().collect()
            }
        };
        let mut out = String::new();
        for (i, row) in rows.iter().enumerate() {
            let Some(range) = self.columns(first.row + i) else {
                continue;
            };
            if i > 0 {
                out.push_str(row.joins.as_deref().unwrap_or("\n"));
            }
            let line: String = cells(row)
                .into_iter()
                .filter(|c| c.taken(row, range))
                .map(|c| c.text)
                .collect();
            out.push_str(line.trim_end());
        }
        // Without the blank rows and borders it began or ended on.
        out.trim_end().trim_start_matches('\n').to_owned()
    }
}

impl Part {
    /// The cell of this part under `at`, a cell of the screen; from outside it, its end on that
    /// side.
    fn cell(self, at: Cell, frame: &Frame) -> Cell {
        match self {
            Self::Feed if at.row < frame.feed => Cell {
                row: frame.top + at.row,
                ..at
            },
            Self::Feed => Cell {
                row: frame.top + frame.feed.saturating_sub(1),
                column: usize::MAX,
            },
            Self::Around if at.row < frame.feed => Cell {
                row: frame.feed,
                column: 0,
            },
            Self::Around => at,
        }
    }
}

/// One grapheme of a row: its text, its span and the columns it takes.
struct Grapheme<'a> {
    text: &'a str,
    span: usize,
    left: usize,
    right: usize,
}

impl Grapheme<'_> {
    /// Whether a mark over the columns `start..=end` of its `row` takes it: whole when it is
    /// wide, and not when it is only drawn around the text.
    fn taken(&self, row: &Line, (start, end): (usize, usize)) -> bool {
        self.left <= end && self.right >= start && !row.spans[self.span].style.decor
    }
}

fn cells(row: &Line) -> Vec<Grapheme<'_>> {
    let mut at = 0;
    let mut out = Vec::new();
    for (span, s) in row.spans.iter().enumerate() {
        for text in s.text.graphemes(true) {
            let width = styled::width(text).max(1);
            out.push(Grapheme {
                text,
                span,
                left: at,
                right: at + width - 1,
            });
            at += width;
        }
    }
    out
}

fn painted(row: &Line, range: (usize, usize)) -> Line {
    let mut out = Line::default();
    for cell in cells(row) {
        let mut style = row.spans[cell.span].style.clone();
        if cell.taken(row, range) {
            style.reverse = !style.reverse;
        }
        out.push(cell.text, style);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::tui::boxed;
    use crate::frontend::tui::feed::Block;
    use crate::frontend::tui::layout;
    use crate::frontend::tui::view::View;
    use crate::io::clock;
    use crate::text::styled::Style;

    fn at(row: usize, column: usize) -> Cell {
        Cell { row, column }
    }

    /// A screen of `rows` with no conversation on it.
    fn screen(rows: Vec<Line>) -> Frame {
        Frame {
            rows,
            ..Frame::default()
        }
    }

    /// What dragging from `from` to `to` copies.
    fn dragged(from: Cell, to: Cell, frame: &Frame, feed: &Feed) -> Option<String> {
        let mut selection = Selection::start(from, frame, clock::instant());
        selection.extend(to, frame);
        selection.let_go(frame, feed).map(str::to_owned)
    }

    fn rows() -> Frame {
        screen(vec![
            Line::plain("first row   "),
            Line::plain("second"),
            Line::plain("third row"),
        ])
    }

    /// A conversation of `n` one-row notices, a blank row between each, over a bar of one row.
    fn notices(feed: &mut Feed, n: std::ops::Range<usize>) {
        for i in n {
            feed.notice(&format!("n{i}"), "muted");
        }
    }

    fn compose(feed: &mut Feed, view: &mut View) -> Frame {
        layout::compose(
            feed,
            view,
            &[Line::plain("bar")],
            &[],
            (40, 10),
            clock::instant(),
        )
    }

    #[test]
    fn a_drag_copies_from_where_it_started_to_where_it_ends_either_way() {
        let (frame, feed) = (rows(), Feed::new());
        let copied = |from, to| dragged(from, to, &frame, &feed).unwrap();
        assert_eq!(copied(at(0, 6), at(2, 4)), "row\nsecond\nthird");
        assert_eq!(copied(at(2, 4), at(0, 6)), "row\nsecond\nthird");
        assert_eq!(copied(at(1, 4), at(1, 1)), "econ");
    }

    #[test]
    fn letting_go_where_it_started_is_a_click() {
        let (frame, feed) = (rows(), Feed::new());
        let mut selection = Selection::start(at(1, 2), &frame, clock::instant());
        assert!(selection.is_click());
        selection.extend(at(1, 3), &frame);
        assert!(!selection.is_click());
        selection.extend(at(1, 2), &frame);
        assert!(selection.is_click());
        // Nothing but blank cells is nothing to copy.
        assert_eq!(dragged(at(0, 9), at(0, 11), &frame, &feed), None);
    }

    #[test]
    fn a_mark_stays_on_its_text_while_the_conversation_grows_and_scrolls() {
        let (mut feed, mut view) = (Feed::new(), View::default());
        notices(&mut feed, 0..20);
        let frame = compose(&mut feed, &mut view);
        let row = frame.rows.iter().position(|r| r.text() == "n18").unwrap();
        let mut selection = Selection::start(at(row, 0), &frame, clock::instant());
        selection.extend(at(row, 1), &frame);
        assert_eq!(selection.let_go(&frame, &feed), Some("n1"));
        notices(&mut feed, 20..22);
        view.scroll(-1);
        let frame = compose(&mut feed, &mut view);
        assert!(selection.follow(&frame, &feed));
        let mut shown = frame.rows.clone();
        selection.paint(&frame, &mut shown);
        let marked: Vec<String> = shown
            .iter()
            .map(Line::to_tagged)
            .filter(|r| r.contains("reverse"))
            .collect();
        assert_eq!(marked, ["[muted+reverse]n1[/][muted]8[/]"]);
    }

    #[test]
    fn a_mark_goes_once_its_text_is_no_longer_there() {
        let (mut frame, feed) = (rows(), Feed::new());
        let mut selection = Selection::start(at(1, 0), &frame, clock::instant());
        selection.extend(at(1, 5), &frame);
        selection.let_go(&frame, &feed);
        assert!(selection.follow(&frame, &feed));
        frame.rows[1] = Line::plain("other");
        assert!(!selection.follow(&frame, &feed));
    }

    #[test]
    fn held_past_the_conversation_it_scrolls_on_at_its_pace() {
        let (mut feed, mut view) = (Feed::new(), View::default());
        notices(&mut feed, 0..20);
        let frame = compose(&mut feed, &mut view);
        let (start, pace) = (clock::instant(), limits::get().tui.drag_scroll_ms.ms());
        let mut selection = Selection::start(at(4, 0), &frame, start);
        selection.extend(at(0, 0), &frame);
        assert_eq!(selection.scroll(&frame, start), 0);
        assert_eq!(selection.scroll(&frame, start + pace), -1);
        assert_eq!(selection.scroll(&frame, start + pace), 0);
        view.scroll(-1);
        let scrolled = compose(&mut feed, &mut view);
        selection.follow(&scrolled, &feed);
        assert_eq!(
            selection.to,
            at(frame.top - 1, 0),
            "it goes on past the top"
        );
        // Over the bar it scrolls down, and takes none of the bar.
        selection.extend(at(9, 2), &frame);
        assert_eq!(selection.scroll(&frame, start + pace * 2), 1);
        assert!(!selection.let_go(&frame, &feed).unwrap().contains("bar"));
        // Along the top row it marks that row and scrolls nothing.
        let mut along = Selection::start(at(0, 0), &frame, start);
        along.extend(at(0, 3), &frame);
        assert_eq!(along.scroll(&frame, start + pace), 0);
    }

    #[test]
    fn the_covered_cells_show_reversed_and_keep_their_text_and_colours() {
        let mut row = Line::styled("ab", Style::fg("accent"));
        row.push("cd", Style::default());
        let frame = screen(vec![row, Line::plain("untouched")]);
        let mut selection = Selection::start(at(0, 1), &frame, clock::instant());
        selection.extend(at(0, 2), &frame);
        let mut rows = frame.rows.clone();
        selection.paint(&frame, &mut rows);
        assert_eq!(
            rows[0].to_tagged(),
            "[accent]a[/][accent+reverse]b[/][reverse]c[/]d"
        );
        assert_eq!(rows[1].to_tagged(), "untouched");
    }

    #[test]
    fn a_wrapped_line_in_a_card_copies_whole_and_without_its_border() {
        let command = "cargo test --locked --bins select";
        let body = Line::plain(command).wrap(boxed::inner(20), &Line::plain("  "));
        assert!(body.len() > 2, "it wrapped: {body:?}");
        let frame = screen(boxed::boxed(Line::plain("bash"), &body, 20));
        let end = at(frame.rows.len() - 1, 19);
        let copied = |from| dragged(from, end, &frame, &Feed::new()).unwrap();
        assert_eq!(copied(at(1, 0)), command);
        // From the middle of it, where a row goes on from the one above.
        assert_eq!(copied(at(2, 0)), "--locked --bins select");
    }

    #[test]
    fn a_code_block_copies_as_it_was_written_without_the_replys_indent() {
        let code = "def f():\n    return 1\n\nf()";
        let mut feed = Feed::new();
        feed.push(Block::Reply {
            md: format!("Here:\n\n```py\n{code}\n```"),
            first: true,
        });
        let frame = compose(&mut feed, &mut View::default());
        let first = frame.rows.iter().position(|r| r.text().contains("def"));
        let first = first.unwrap();
        let copied = dragged(at(first, 0), at(first + 3, 39), &frame, &feed);
        assert_eq!(copied.as_deref(), Some(code));
    }

    #[test]
    fn a_wide_character_is_taken_whole_from_either_of_its_cells() {
        let frame = screen(vec![Line::plain("a漢b")]);
        let copied = dragged(at(0, 2), at(0, 3), &frame, &Feed::new());
        assert_eq!(copied.as_deref(), Some("漢b"));
    }
}

//! Highlighting with the left button, as a terminal's own selection does: a drag marks the cells
//! from where it started to where the pointer is, row by row, and letting go copies them. It
//! stands in for the terminal's, which the mouse reports take away.
//! CEILING: it marks screen cells, so a drag past the top or bottom does not scroll.

use unicode_segmentation::UnicodeSegmentation;

use crate::text::styled::{self, Line};

/// A screen cell, zero-based.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cell {
    pub row: usize,
    pub column: usize,
}

#[derive(Debug)]
pub struct Selection {
    from: Cell,
    to: Cell,
}

impl Selection {
    pub fn start(at: Cell) -> Self {
        Self { from: at, to: at }
    }

    pub fn extend(&mut self, to: Cell) {
        self.to = to;
    }

    /// Whether it covers more than the cell it started on; a press let go where it began is a
    /// click.
    pub fn dragged(&self) -> bool {
        self.from != self.to
    }

    /// The columns of `row` it covers, both ends included.
    fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (first, last) = if self.from <= self.to {
            (self.from, self.to)
        } else {
            (self.to, self.from)
        };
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

    /// Shows the cells it copies reversed.
    pub fn paint(&self, rows: &mut [Line]) {
        for (i, row) in rows.iter_mut().enumerate() {
            if let Some(range) = self.columns(i) {
                *row = painted(row, range);
            }
        }
    }

    /// The covered text, as it was before it was wrapped and put behind indents and borders, each
    /// line without the spaces that end it.
    pub fn text(&self, rows: &[Line]) -> String {
        let covered = rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| Some((row, self.columns(i)?)));
        let mut out = String::new();
        for (i, (row, range)) in covered.enumerate() {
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
    use crate::frontend::tui::feed::{Block, Feed};
    use crate::text::styled::Style;

    fn at(row: usize, column: usize) -> Cell {
        Cell { row, column }
    }

    fn rows() -> Vec<Line> {
        vec![
            Line::plain("first row   "),
            Line::plain("second"),
            Line::plain("third row"),
        ]
    }

    #[test]
    fn a_drag_copies_from_where_it_started_to_where_it_ends_either_way() {
        let mut selection = Selection::start(at(0, 6));
        selection.extend(at(2, 4));
        assert_eq!(selection.text(&rows()), "row\nsecond\nthird");
        let mut backwards = Selection::start(at(2, 4));
        backwards.extend(at(0, 6));
        assert_eq!(backwards.text(&rows()), "row\nsecond\nthird");
        let mut within = Selection::start(at(1, 4));
        within.extend(at(1, 1));
        assert_eq!(within.text(&rows()), "econ");
    }

    #[test]
    fn letting_go_where_it_started_is_a_click() {
        let mut selection = Selection::start(at(1, 2));
        assert!(!selection.dragged());
        selection.extend(at(1, 3));
        assert!(selection.dragged());
        selection.extend(at(1, 2));
        assert!(!selection.dragged());
    }

    #[test]
    fn the_covered_cells_show_reversed_and_keep_their_text_and_colours() {
        let mut row = Line::styled("ab", Style::fg("accent"));
        row.push("cd", Style::default());
        let mut rows = vec![row, Line::plain("untouched")];
        let mut selection = Selection::start(at(0, 1));
        selection.extend(at(0, 2));
        selection.paint(&mut rows);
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
        let rows = boxed::boxed(Line::plain("bash"), &body, 20);
        assert!(body.len() > 2, "it wrapped: {body:?}");
        let mut all = Selection::start(at(1, 0));
        all.extend(at(rows.len() - 1, 19));
        assert_eq!(all.text(&rows), command);
        // From the middle of a row that goes on from the one above.
        let mut rest = Selection::start(at(2, 0));
        rest.extend(at(rows.len() - 1, 19));
        assert_eq!(rest.text(&rows), "--locked --bins select");
    }

    #[test]
    fn a_code_block_copies_as_it_was_written_without_the_replys_indent() {
        let code = "def f():\n    return 1\n\nf()";
        let mut feed = Feed::new();
        feed.push(Block::Reply {
            md: format!("Here:\n\n```py\n{code}\n```"),
            first: true,
        });
        let total = feed.measure(60, crate::io::clock::instant());
        let rows: Vec<Line> = feed
            .rows(0, total)
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        let first = rows.iter().position(|r| r.text().contains("def")).unwrap();
        let mut selection = Selection::start(at(first, 0));
        selection.extend(at(first + 3, 59));
        assert_eq!(selection.text(&rows), code);
    }

    #[test]
    fn a_wide_character_is_taken_whole_from_either_of_its_cells() {
        let rows = vec![Line::plain("a漢b")];
        let mut selection = Selection::start(at(0, 2));
        selection.extend(at(0, 3));
        assert_eq!(selection.text(&rows), "漢b");
    }
}

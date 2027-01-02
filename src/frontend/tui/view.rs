//! Where the transcript is scrolled to. It follows the newest output until scrolled up, holds
//! still while more arrives, and follows again once scrolled back to the bottom.

#[derive(Default)]
pub struct View {
    /// The first row shown, while not following.
    top: Option<usize>,
    /// Where it was following when it was made to hold still.
    held: Option<usize>,
    /// The transcript and viewport heights of the last frame, which scrolling moves within.
    total: usize,
    height: usize,
}

impl View {
    /// The first row to show of `total` in `height` rows.
    pub fn top(&mut self, total: usize, height: usize) -> usize {
        self.total = total;
        self.height = height;
        let bottom = self.bottom();
        match self.top {
            Some(top) if top < bottom => top,
            held @ Some(_) if held == self.held => bottom,
            _ => {
                self.top = None;
                bottom
            }
        }
    }

    /// Moves by `rows`, negative is up; reaching the bottom follows again.
    pub fn scroll(&mut self, rows: isize) {
        let bottom = self.bottom();
        let to = self
            .top
            .unwrap_or(bottom)
            .saturating_add_signed(rows)
            .min(bottom);
        self.top = (to < bottom).then_some(to);
    }

    /// Holds still while more arrives, as when text is being marked, until `let_go`.
    pub fn hold(&mut self) {
        if self.top.is_none() {
            self.top = Some(self.bottom());
            self.held = self.top;
        }
    }

    /// Follows again if it did before `hold` and was not scrolled since.
    pub fn let_go(&mut self) {
        if let Some(held) = self.held.take()
            && self.top == Some(held)
        {
            self.top = None;
        }
    }

    /// A page is the viewport less one row, so a line of context stays in view.
    pub fn page(&self) -> isize {
        self.height.saturating_sub(1).max(1) as isize
    }

    fn bottom(&self) -> usize {
        self.total.saturating_sub(self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_until_scrolled_up_then_holds_still() {
        let mut view = View::default();
        assert_eq!(view.top(5, 10), 0, "short transcripts start at the top");
        assert_eq!(view.top(30, 10), 20);
        view.scroll(-3);
        assert_eq!(view.top(30, 10), 17);
        // New output arrives; the view stays put.
        assert_eq!(view.top(40, 10), 17);
        view.scroll(-100);
        assert_eq!(view.top(40, 10), 0);
    }

    #[test]
    fn holds_still_while_held_then_follows_again_unless_it_was_scrolled() {
        let mut view = View::default();
        view.top(30, 10);
        view.hold();
        assert_eq!(view.top(30, 10), 20, "nothing new yet");
        assert_eq!(view.top(40, 10), 20);
        view.let_go();
        assert_eq!(view.top(40, 10), 30);
        view.hold();
        view.scroll(-5);
        view.let_go();
        assert_eq!(view.top(50, 10), 25);
    }

    #[test]
    fn scrolling_back_to_the_bottom_follows_again() {
        let mut view = View::default();
        view.top(30, 10);
        view.scroll(-5);
        view.scroll(100);
        assert_eq!(view.top(50, 10), 40);
        assert_eq!(view.page(), 9);
    }
}

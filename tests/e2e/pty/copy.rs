//! Copying to the clipboard. Linux only: DISPLAY is cleared, so a copy goes out as OSC 52, which
//! the test reads. Elsewhere it would hit the developer's clipboard.

use super::harness::{COLS, CTRL_C, ESC, ROWS, Session, WAIT, in_session};
use crate::Sandbox;
use crate::fake_crowbot::{ENV_KEY, Fake, Reply};

impl Session {
    pub fn right_click(&mut self, row: usize) {
        self.press(row, 2);
    }

    /// What the mouse reports of `cell` as (row, column), zero-based: SGR mouse encoding, which
    /// counts from one.
    fn mouse(&mut self, event: u8, (row, column): (usize, usize), end: char) {
        self.send(&format!("\x1b[<{event};{};{}{end}", column + 1, row + 1));
    }

    /// The left button goes down on `from` and is moved to `to`, still down.
    pub fn hold(&mut self, from: (usize, usize), to: (usize, usize)) {
        self.mouse(0, from, 'M');
        self.mouse(32, to, 'M');
    }

    pub fn let_go(&mut self, at: (usize, usize)) {
        self.mouse(0, at, 'm');
    }

    pub fn drag(&mut self, from: (usize, usize), to: (usize, usize)) {
        self.hold(from, to);
        self.let_go(to);
    }

    /// The text last put on the clipboard, once the copied note shows.
    #[track_caller]
    pub fn copied(&mut self) -> String {
        use base64::Engine;
        self.poll(WAIT, "no copied note", |s| {
            s.row(0).contains("✓ Copied").then_some(())
        });
        let written = String::from_utf8_lossy(&self.written).into_owned();
        let (_, osc) = written.rsplit_once("\x1b]52;c;").expect("an OSC 52");
        let carried = osc.split('\x07').next().unwrap();
        let text = base64::engine::general_purpose::STANDARD.decode(carried);
        String::from_utf8(text.unwrap()).unwrap()
    }

    /// The zero-based column where `text` starts on screen row `row`.
    #[track_caller]
    pub fn column_of(&self, row: usize, text: &str) -> usize {
        let shown = self.row(row);
        let at = shown
            .find(text)
            .unwrap_or_else(|| panic!("row {row} is {shown:?}"));
        shown[..at].chars().count()
    }

    pub fn highlighted(&self, row: usize, column: usize) -> bool {
        let screen = self.screen.screen();
        screen
            .cell(row as u16, column as u16)
            .is_some_and(|cell| cell.inverse())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn right_click_copies_a_reply_and_says_so_at_the_top_right() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("hi");
        s.wait_for("Hello there!");
        let row = s.row_of("Hello there!");
        s.right_click(row);
        s.wait_copied("Hello there!");
        s.poll(WAIT, "the copied note stayed", |s| {
            (!s.row(0).contains("✓ Copied")).then_some(())
        });
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_copy_copies_the_last_reply() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("/copy");
        s.wait_for("Nothing to copy yet");
        s.submit("hi");
        s.wait_for("Hello there!");
        s.submit("/copy");
        s.wait_copied("Hello there!");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn right_click_copies_the_pairing_code_from_its_card() {
    let fake = Fake::start().await;
    fake.pair_after(100);
    in_session(&fake, Sandbox::default(), None, |s| {
        s.wait_for("type /login");
        s.submit("/login");
        s.wait_for("Log in to crowbot");
        s.send("1");
        s.wait_for("right-click copies it");
        s.right_click(2);
        s.wait_copied("ABCD-1234");
        s.send(ESC);
        s.wait_gone("Log in to crowbot");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drag_highlights_and_copies_what_it_covers_and_ctrl_c_copies_it_again() {
    let fake = Fake::start().await;
    fake.script([Reply::sse("hello.sse")]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("hi");
        s.wait_for("Hello there!");
        s.type_text("draft");
        let row = s.row_of("Hello there!");
        let column = s.column_of(row, "Hello");
        s.drag((row, column), (row, column + 4));
        s.wait_copied("Hello");
        s.poll(WAIT, "the drag was never highlighted", |s| {
            s.highlighted(row, column + 4).then_some(())
        });
        assert!(!s.highlighted(row, column + 5));
        // On a highlight, Ctrl+C copies instead of clearing the editor, and the highlight goes.
        s.wait_gone("✓ Copied");
        s.written.clear();
        s.send(CTRL_C);
        s.wait_copied("Hello");
        s.poll(WAIT, "the highlight stayed", |s| {
            (!s.highlighted(row, column)).then_some(())
        });
        assert!(s.contents().contains("› draft"), "{}", s.contents());
        // With the highlight gone, Ctrl+C clears the editor again.
        s.send(CTRL_C);
        s.wait_gone("› draft");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_right_click_away_from_any_message_and_ctrl_v_paste_the_clipboard() {
    let fake = Fake::start().await;
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        // DISPLAY is cleared, so there is no clipboard to read, and both say so.
        let bar = s.row_of("Ask crowbot anything");
        s.right_click(bar);
        s.poll(WAIT, "no note for an empty clipboard", |s| {
            s.row(0).contains("Nothing to paste").then_some(())
        });
        s.wait_gone("Nothing to paste");
        s.send("");
        s.poll(WAIT, "no note for Ctrl+V", |s| {
            s.row(0).contains("Nothing to paste").then_some(())
        });
    })
    .await;
}

/// The lines `line 1` to `line 60`, as markdown that keeps each on its own row.
fn sixty_lines() -> String {
    (1..=60).map(|i| format!("line {i}  \n")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drag_held_past_either_edge_scrolls_and_copies_what_it_went_over() {
    let fake = Fake::start().await;
    fake.script([Reply::text(&sixty_lines())]);
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), |s| {
        s.submit("count");
        s.wait_done("line 60");
        let end = s.row_of("line 60");
        s.hold((end, 20), (0, 0));
        // The prompt is above the first line.
        s.wait_for("▌ count");
        s.let_go((0, 0));
        let up = s.copied();
        assert!(up.ends_with("line 59\nline 60"), "{up}");
        assert!(up.contains("\nline 1\nline 2\n"), "{up}");
        s.wait_gone("✓ Copied");
        // Down again, from the top to past the bar.
        let start = s.row_of("line 2");
        let bar = usize::from(ROWS) - 1;
        s.hold((start, 0), (bar, 10));
        s.wait_for("line 60");
        s.let_go((bar, 10));
        let lines: Vec<String> = (2..=60).map(|i| format!("line {i}")).collect();
        assert_eq!(s.copied(), lines.join("\n"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_text_under_a_held_button_stays_while_a_reply_arrives() {
    let fake = std::sync::Arc::new(Fake::start().await);
    fake.script([
        Reply::text("The answer is 42."),
        Reply::text(&sixty_lines()),
    ]);
    let held = fake.clone();
    in_session(&fake, Sandbox::default(), Some(ENV_KEY), move |s| {
        s.submit("ask");
        s.wait_done("The answer is 42.");
        held.hold_chats(true);
        s.submit("count");
        s.wait_for("esc to interrupt");
        let row = s.row_of("The answer is 42.");
        let from = s.column_of(row, "answer");
        s.hold((row, from), (row, from + 5));
        // The reply scrolls the text away unless crowbot has read the mouse by then.
        s.poll(WAIT, "nothing is marked", |s| {
            s.highlighted(row, from + 5).then_some(())
        });
        held.hold_chats(false);
        s.wait_gone("esc to interrupt");
        assert_eq!(s.row_of("The answer is 42."), row, "{}", s.contents());
        s.let_go((row, from + 5));
        assert_eq!(s.copied(), "answer");
        // The view follows the reply again.
        s.wait_for("line 60");
    })
    .await;
}

const CTRL_V: &str = "\x16";

/// A Wayland session whose clipboard is what the script `body` prints.
fn wayland(body: &str) -> Sandbox {
    let mut sandbox = Sandbox::default();
    sandbox.set_env("WAYLAND_DISPLAY", "none-of-the-developers");
    sandbox.put_program("wl-paste", body);
    sandbox
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paste_on_wayland_adds_its_lines_to_the_editor_and_sends_nothing() {
    let fake = Fake::start().await;
    let sandbox = wayland("printf 'one\\ntwo'");
    in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.send(CTRL_V);
        s.wait_for("› one");
        s.wait_for("two");
        s.type_text("!");
        s.wait_for("two!");
        s.send(CTRL_C);
    })
    .await;
    assert!(fake.chats().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_takes_a_paste_and_gives_nothing_it_hides_to_a_copy() {
    let fake = Fake::start().await;
    let sandbox = wayland("printf '1234 5678 9012 3456'");
    in_session(&fake, sandbox, None, |s| {
        s.wait_for("type /login");
        s.submit("/login");
        s.wait_for("Log in to crowbot");
        s.send("2");
        s.wait_for("✎");
        s.send(CTRL_V);
        let hidden = "•••• •••• •••• 3456";
        s.wait_for(hidden);
        let row = s.row_of(hidden);
        s.drag((row, 0), (row, usize::from(COLS) - 1));
        assert_eq!(s.copied(), hidden);
        s.send(ESC);
        s.wait_gone(hidden);
        s.send(ESC);
        s.wait_gone("Log in to crowbot");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clipboard_that_does_not_answer_holds_nothing_up() {
    let fake = Fake::start().await;
    let sandbox = wayland("exec sleep 60");
    in_session(&fake, sandbox, Some(ENV_KEY), |s| {
        s.send(CTRL_V);
        s.type_text("still here");
        s.wait_for("› still here");
        assert!(
            !s.contents().contains("Nothing to paste"),
            "{}",
            s.contents()
        );
        s.wait_for("Nothing to paste");
        s.send(CTRL_C);
    })
    .await;
}

//! The clipboard: the system's, else the terminal's (OSC 52), which also reaches the user's own
//! machine from a session over SSH.

use std::sync::{LazyLock, Mutex, PoisonError};

use crate::io::term;

// On X11 the copying process serves every paste itself, so the clipboard lives as long as
// crowbot does.
// CEILING: X11 (Xwayland included) through arboard; a Wayland session without Xwayland uses
// `wl-copy` when it is on PATH, else OSC 52. Upgrade: arboard's `wayland-data-control`.
static SYSTEM: LazyLock<Mutex<Option<arboard::Clipboard>>> =
    LazyLock::new(|| Mutex::new(arboard::Clipboard::new().ok()));

/// Puts `text` on the clipboard.
/// CEILING: with no system clipboard and a terminal that ignores OSC 52 (GNOME Terminal over SSH),
/// nothing lands and nothing says so.
pub fn copy(text: &str) {
    #[cfg(unix)]
    if wayland(text) {
        return;
    }
    let mut system = SYSTEM.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(clipboard) = system.as_mut()
        && clipboard.set_text(text).is_ok()
    {
        return;
    }
    osc52(text);
}

/// Wayland's own clipboard, through `wl-copy`; `false` when not on Wayland or it is missing.
#[cfg(unix)]
fn wayland(text: &str) -> bool {
    if crate::io::env::var("WAYLAND_DISPLAY").is_none() {
        return false;
    }
    let Some(program) = crate::io::proc::which("wl-copy") else {
        return false;
    };
    crate::io::proc::write_stdin(&program, &[], text.as_bytes()).is_ok()
}

/// Asks the terminal to set the clipboard, which works across SSH.
fn osc52(text: &str) {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    term::out(&format!("\x1b]52;c;{encoded}\x07"));
}

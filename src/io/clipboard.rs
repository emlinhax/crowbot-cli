//! The clipboard: the system's, else a Wayland session's through wl-clipboard, else, for copying,
//! the terminal's (OSC 52), which also reaches the user's own machine from a session over SSH.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use crate::config::limits;
use crate::io::{clock, env, proc, term};

// On X11 the copying process serves every paste itself, so the clipboard lives as long as
// crowbot does. Under Wayland it needs Xwayland.
static SYSTEM: LazyLock<Mutex<Option<arboard::Clipboard>>> =
    LazyLock::new(|| Mutex::new(arboard::Clipboard::new().ok()));

/// Puts `text` on the clipboard.
/// CEILING: with neither clipboard and a terminal that ignores OSC 52 (GNOME Terminal over SSH),
/// nothing lands and nothing says so.
pub fn copy(text: &str) {
    // Busy with a paste that gets no answer, it is passed over rather than waited for.
    if let Ok(mut system) = SYSTEM.try_lock()
        && let Some(clipboard) = system.as_mut()
        && clipboard.set_text(text).is_ok()
    {
        return;
    }
    let Some(wl_copy) = wayland("wl-copy") else {
        return osc52(text);
    };
    let text = text.to_owned();
    tokio::spawn(async move {
        if (proc::feed(&wl_copy, &[], text.as_bytes(), limit()).await).is_err() {
            osc52(&text);
        }
    });
}

/// The clipboard's text, if it has any. The program it was copied in hands it over, and may not
/// answer.
/// CEILING: over SSH it is the remote machine's (usually none); the terminal's own paste key,
/// which arrives as a paste, still reaches the user's clipboard.
pub async fn paste() -> Option<String> {
    let system = tokio::task::spawn_blocking(|| {
        let mut system = SYSTEM.lock().unwrap_or_else(PoisonError::into_inner);
        system.as_mut()?.get_text().ok()
    });
    let text = match clock::timeout(limit(), system).await {
        Ok(Ok(Some(text))) => text,
        _ => wl_paste(&wayland("wl-paste")?).await?,
    };
    (!text.is_empty()).then_some(text)
}

async fn wl_paste(program: &Path) -> Option<String> {
    let args = ["--no-newline", "--type", "text"].map(str::to_owned);
    let out = proc::exec(&proc::Program {
        program,
        args: &args,
        cwd: Path::new("."),
        env: &[],
        unset: &[],
        timeout: limit(),
    })
    .await
    .ok()?;
    out.ok().then(|| String::from_utf8(out.stdout).ok())?
}

/// One of wl-clipboard's programs, in a Wayland session that has it.
fn wayland(program: &str) -> Option<PathBuf> {
    env::var("WAYLAND_DISPLAY").and_then(|_| proc::which(program))
}

fn limit() -> Duration {
    limits::get().proc.clipboard_ms.ms()
}

/// Asks the terminal to set the clipboard, which works across SSH.
fn osc52(text: &str) {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    term::out(&format!("\x1b]52;c;{encoded}\x07"));
}

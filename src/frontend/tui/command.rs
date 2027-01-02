//! Session commands, run as futures beside input so a slow one (`/models --refresh`) never
//! freezes the screen.

use futures_util::future::BoxFuture;

use crate::api::account::{self, Me};
use crate::api::error::ApiError;
use crate::app::App;
use crate::commands::{self, Ctx, Missing, Outcome, Scope, Session};
use crate::config::limits;
use crate::frontend::tui::ui;
use crate::io::clipboard;
use crate::mcp::Servers;
use crate::models::{self, Catalog, Want};
use crate::snapshot::Shadow;
use crate::text::template;

/// What finished in the background.
pub enum Work {
    Command(anyhow::Result<Outcome>),
    /// The live model list, to pick from when that is what it was fetched for.
    Catalog {
        catalog: Catalog,
        pick: bool,
    },
    /// The account as the key of generation `changes` (`Api::key_changes`) sees it.
    Account {
        changes: u64,
        result: Result<Me, ApiError>,
    },
    /// The MCP servers have started, or failed to.
    Servers,
    /// The clipboard's text, to go to whatever has the keys; `None` when it has none.
    Pasted(Option<String>),
}

/// Starts `line` (what followed the `/`); `Err` is the notice for a command that does not run
/// here.
pub fn start<'a>(
    app: &'a App,
    line: &str,
    session: Session,
) -> Result<BoxFuture<'a, Work>, String> {
    let (name, args) = commands::split(line).ok_or_else(String::new)?;
    let command = commands::lookup(&name, Scope::Session).map_err(|missing| {
        let text = &ui::get().text;
        let typed = Scope::Session.invoke(&name);
        match missing {
            Missing::Unknown => template::fill(
                &text.unknown_command,
                &[
                    ("command", &typed),
                    ("help", &Scope::Session.invoke("help")),
                ],
            ),
            Missing::Elsewhere(spec) => commands::elsewhere(spec, Scope::Session),
        }
    })?;
    Ok(Box::pin(async move {
        let cx = Ctx {
            app,
            scope: Scope::Session,
            session: Some(session),
        };
        Work::Command(command.run(&cx, &args).await)
    }))
}

/// A live model list, fetched without holding up input, to `pick` from or to go on with.
pub fn refresh_catalog(app: &App, pick: bool) -> BoxFuture<'_, Work> {
    Box::pin(async move {
        Work::Catalog {
            catalog: models::load(&app.api, &app.paths, Want::Live).await,
            pick,
        }
    })
}

/// Starts the MCP servers behind the welcome screen; quitting ends those still on their way.
pub fn start_servers(servers: &Servers) -> BoxFuture<'_, Work> {
    Box::pin(async move {
        servers.start().await;
        Work::Servers
    })
}

pub fn paste<'a>() -> BoxFuture<'a, Work> {
    Box::pin(async { Work::Pasted(clipboard::paste().await) })
}

/// How the files differ from the snapshot `before`, whoever changed them. With none, nothing was
/// changed, unless snapshots are off.
pub fn diff(shadow: &Shadow, before: Option<String>) -> BoxFuture<'_, Work> {
    let words = &ui::get().diff;
    Box::pin(async move {
        let diff = match (before, shadow.off()) {
            (Some(before), _) => shadow.diff(&before).await,
            (None, Some(why)) => Err(why),
            (None, None) => return Work::Command(Ok(words.none.as_str().into())),
        };
        Work::Command(match diff {
            Ok(diff) if diff.is_empty() => Ok(words.same.as_str().into()),
            Ok(diff) => Ok(shown(&diff).into()),
            Err(why) => Err(anyhow::anyhow!(template::fill(
                &words.failed,
                &[("why", &why)]
            ))),
        })
    })
}

/// `diff` as markdown, its start alone when it is too long to read here.
fn shown(diff: &str) -> String {
    let most = limits::get().tui.diff_lines.value;
    let lines: Vec<&str> = diff.lines().collect();
    let text = lines[..lines.len().min(most)].join("\n");
    // A fence longer than any run of backticks in the files.
    let longest = text.split(|c| c != '`').map(str::len).max();
    let fence = "`".repeat(longest.unwrap_or(0).max(2) + 1);
    let mut shown = format!("{fence}diff\n{text}\n{fence}");
    if lines.len() > most {
        let vars = [
            ("shown", most.to_string()),
            ("total", lines.len().to_string()),
        ];
        let vars = vars.each_ref().map(|(k, v)| (*k, v.as_str()));
        shown.push_str(&format!(
            "\n\n{}",
            template::fill(&ui::get().diff.cut, &vars)
        ));
    }
    shown
}

/// Where the account stands now, tagged with the key it was asked with.
pub fn refresh_account(app: &App) -> BoxFuture<'_, Work> {
    let changes = app.api.key_changes();
    Box::pin(async move {
        Work::Account {
            changes,
            result: account::me(&app.api).await,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_snapshots_a_diff_says_why_there_is_none() {
        let shadow = Shadow::none("no git here".into());
        let Work::Command(Err(why)) = diff(&shadow, None).await else {
            panic!("it claimed to know");
        };
        assert_eq!(why.to_string(), "cannot tell what changed: no git here");
    }

    #[test]
    fn a_diff_is_fenced_past_its_own_backticks_and_cut_when_long() {
        let text = shown("-```rust\n+````\n");
        assert_eq!(text, "`````diff\n-```rust\n+````\n`````");
        let most = limits::get().tui.diff_lines.value;
        let text = shown(&"+x\n".repeat(most + 3));
        assert_eq!(text.matches("+x").count(), most);
        assert!(text.ends_with(&format!("first {most} of {} lines.", most + 3)));
    }
}

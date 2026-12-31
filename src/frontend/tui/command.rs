//! Session commands, run as futures beside input so a slow one (`/models --refresh`) never
//! freezes the screen.

use futures_util::future::BoxFuture;

use crate::api::account::{self, Me};
use crate::api::error::ApiError;
use crate::app::App;
use crate::commands::{self, Ctx, Missing, Outcome, Scope, Session};
use crate::frontend::tui::ui;
use crate::mcp::Servers;
use crate::models::{self, Catalog, Want};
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

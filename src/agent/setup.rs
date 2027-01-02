//! What a session needs before its first run, set up the same way for both frontends. It is per
//! session, not part of `App`: `logout` should not load the model catalog.

use std::path::Path;
use std::sync::Arc;

use anyhow::anyhow;

use crate::app::App;
use crate::config::settings::{Overrides, Settings};
use crate::live::budget::Meter;
use crate::live::state::Shared;
use crate::mcp::Servers;
use crate::mode::{self, Mode};
use crate::models::choice::{self, Choice};
use crate::models::{self, Catalog, Want, preset};
use crate::session::entry::State;
use crate::session::transcript::{Resumed, Transcript};
use crate::snapshot::Shadow;
use crate::tools::{Registry, Toolbox};

pub struct Setup {
    pub catalog: Catalog,
    pub choice: Choice,
    /// The effort to ask for: the command line's, else the resumed session's, else the setting.
    pub effort: Option<String>,
    pub tools: Toolbox,
    pub shared: Shared,
    pub transcript: Transcript,
    /// Set when the session goes on from a file.
    pub resumed: Option<Resumed>,
    /// The model the resumed session used, when crowbot no longer serves it.
    pub gone: Option<String>,
    /// The project's files before each prompt changed them, for /undo.
    pub shadow: Shadow,
    /// The MCP servers config.toml names, for the frontend to start.
    pub mcp: Arc<Servers>,
}

/// A session that goes on from a file.
pub struct Continue<'a> {
    pub path: &'a Path,
    /// Whether its recorded mode comes back too. A headless run keeps the mode it was given, so a
    /// script never inherits AUTO.
    pub mode: bool,
}

/// What a session goes on with.
pub struct Going {
    pub choice: Choice,
    pub effort: Option<String>,
    pub mode: &'static Mode,
    /// The model the session recorded, when crowbot no longer serves it.
    pub gone: Option<String>,
}

impl Setup {
    /// `want` is how current the model list has to be; one that lacks the wanted model is fetched
    /// anew whatever it says.
    pub async fn load(app: &App, from: Option<Continue<'_>>, want: Want) -> anyhow::Result<Self> {
        let (mut catalog, shadow) = tokio::join!(
            models::load(&app.api, &app.paths, want),
            Shadow::open(&app.paths),
        );
        let (transcript, resumed) = match &from {
            Some(from) => {
                let (transcript, resumed) = Transcript::open(from.path)?;
                (transcript, Some(resumed))
            }
            None => (Transcript::create(&app.paths), None),
        };
        let recorded = resumed.as_ref().and_then(|r| r.state.as_ref());
        let mode_too = from.as_ref().is_some_and(|f| f.mode);
        let mut going = going_on(app, &catalog, recorded, mode_too);
        if catalog.outdated() && going.as_ref().map_or(true, |g| g.gone.is_some()) {
            catalog = models::load(&app.api, &app.paths, Want::Live).await;
            going = going_on(app, &catalog, recorded, mode_too);
        }
        let going = going?;
        let mcp = Arc::new(Servers::new(&app.settings, &app.paths, &app.http));
        let own = Registry::builtin(app.settings.shell.as_deref());
        Ok(Self {
            catalog,
            choice: going.choice,
            effort: going.effort,
            tools: Toolbox::joined(own, mcp.clone()),
            shared: Shared::new(going.mode, Meter::new(&app.settings.budget)),
            transcript,
            resumed,
            gone: going.gone,
            shadow,
            mcp,
        })
    }
}

/// The model, effort and mode to go on with, from the command line, then what the session
/// `recorded`, then the settings; the recorded mode only when `mode_too`.
pub fn going_on(
    app: &App,
    catalog: &Catalog,
    recorded: Option<&State>,
    mode_too: bool,
) -> anyhow::Result<Going> {
    let mut wanted = chosen(&app.settings, &app.flags, recorded, mode_too);
    let presets = preset::load(&app.paths);
    let find = |id: &str| choice::find(catalog, &presets, id);
    // A recorded model or preset that can no longer be had gives way to the setting; a typed one
    // is an error below.
    let gone = (recorded.is_some() && find(&wanted.model).is_err())
        .then(|| std::mem::replace(&mut wanted.model, app.settings.model.clone()))
        .filter(|_| app.flags.model.is_none());
    let choice = find(&wanted.model)?;
    let mode_id = wanted.mode.as_deref().unwrap_or(&app.settings.mode);
    let mode = mode::get(mode_id)
        .or_else(|| mode::get(&app.settings.mode))
        .ok_or_else(|| anyhow!("mode was validated"))?;
    Ok(Going {
        choice,
        effort: wanted.effort,
        mode,
        gone,
    })
}

/// What to go on with: the command line's choice, else what the session recorded, else the
/// settings. The mode comes back only when `mode_too`.
fn chosen(
    settings: &Settings,
    flags: &Overrides,
    recorded: Option<&State>,
    mode_too: bool,
) -> State {
    let Some(recorded) = recorded else {
        return State {
            model: settings.model.clone(),
            effort: settings.effort.clone(),
            mode: Some(settings.mode.clone()),
        };
    };
    let recorded_mode = recorded.mode.clone().filter(|_| mode_too);
    State {
        model: match &flags.model {
            Some(_) => settings.model.clone(),
            None => recorded.model.clone(),
        },
        effort: match &flags.effort {
            Some(_) => settings.effort.clone(),
            None => recorded.effort.clone(),
        },
        mode: match &flags.mode {
            Some(_) => Some(settings.mode.clone()),
            None => recorded_mode.or_else(|| Some(settings.mode.clone())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        let dir = tempfile::tempdir().unwrap();
        App::for_tests(dir.path()).settings
    }

    #[test]
    fn the_command_line_beats_the_recorded_state_which_beats_the_settings() {
        let settings = settings();
        let recorded = State {
            model: "fake-coder".into(),
            effort: Some("high".into()),
            mode: Some("auto".into()),
        };
        let none = Overrides::default();
        let resumed = chosen(&settings, &none, Some(&recorded), true);
        assert_eq!(resumed, recorded);
        // Headless keeps its own mode.
        let headless = chosen(&settings, &none, Some(&recorded), false);
        assert_eq!(headless.mode, Some(settings.mode.clone()));
        let flagged = Overrides {
            model: Some(settings.model.clone()),
            ..Overrides::default()
        };
        let mixed = chosen(&settings, &flagged, Some(&recorded), true);
        assert_eq!(
            (mixed.model.as_str(), mixed.effort.as_deref()),
            (settings.model.as_str(), Some("high"))
        );
        let fresh = chosen(&settings, &none, None, true);
        assert_eq!(fresh.model, settings.model);
    }
}

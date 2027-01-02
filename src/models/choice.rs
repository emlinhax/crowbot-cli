//! What a session runs on: a model, or a preset that picks one for each request. Both are chosen
//! by one name, wherever a model's id goes (`--model`, config, prefs.json, a session's record).

use anyhow::anyhow;

use crate::api::models::Model;
use crate::config::paths::Paths;
use crate::config::prefs;
use crate::models::Catalog;
use crate::models::preset::{self, Preset, Routes};

#[derive(Clone, Debug)]
pub enum Choice {
    Model(Model),
    Preset(Routes),
}

impl Choice {
    /// What it is chosen by: the model's id, or the preset's name.
    pub fn id(&self) -> &str {
        match self {
            Self::Model(model) => &model.id,
            Self::Preset(routes) => &routes.id,
        }
    }

    /// The model a request goes to when nothing else is known: the model, or what the preset's
    /// last rule takes.
    pub fn model(&self) -> &Model {
        match self {
            Self::Model(model) => model,
            Self::Preset(routes) => routes.fallback(),
        }
    }

    pub fn preset(&self) -> Option<&Routes> {
        match self {
            Self::Model(_) => None,
            Self::Preset(routes) => Some(routes),
        }
    }
}

/// The model or preset `id` names; a model wins a shared name.
pub fn find(catalog: &Catalog, presets: &[Preset], id: &str) -> anyhow::Result<Choice> {
    if let Some(model) = catalog.get(id) {
        return Ok(Choice::Model(model.clone()));
    }
    match presets.iter().find(|p| p.id == id) {
        Some(preset) => preset.resolve(catalog).map(Choice::Preset),
        None => Err(anyhow!("unknown model `{id}`; see `crowbot models`")),
    }
}

/// A model or preset chosen earlier that can no longer be had.
#[derive(Debug, PartialEq, Eq)]
pub struct Gone {
    pub id: String,
    /// What is wrong with a preset that is still there; `None` when nothing has this name.
    pub problem: Option<String>,
}

/// The first of `wanted` that can be had, and those before it, each once. One that is gone
/// altogether is forgotten if it was remembered from an earlier session.
pub fn first<'a>(
    catalog: &Catalog,
    paths: &Paths,
    wanted: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<(Choice, Vec<Gone>)> {
    let presets = preset::load(paths);
    let mut gone: Vec<Gone> = Vec::new();
    let mut why = None;
    for id in wanted {
        if gone.iter().any(|g| g.id == id) {
            continue;
        }
        let error = match find(catalog, &presets, id) {
            Ok(choice) => return Ok((choice, gone)),
            Err(error) => error,
        };
        let there = presets.iter().any(|p| p.id == id);
        if !there && catalog.current() {
            prefs::forget_model(paths, id);
        }
        gone.push(Gone {
            id: id.to_owned(),
            problem: there.then(|| format!("{error:#}")),
        });
        why.get_or_insert(error);
    }
    Err(why.unwrap_or_else(|| anyhow!("no model was asked for")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io;
    use crate::models::{self as catalogs, Source};

    fn catalog(note: Option<&str>) -> Catalog {
        Catalog {
            models: catalogs::snapshot(),
            source: Source::Snapshot,
            fetched_at: None,
            note: note.map(str::to_owned),
        }
    }

    #[test]
    fn the_first_that_can_be_had_wins_and_what_is_gone_is_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().join("proj"));
        let live = catalog(None);
        let model = live.models[0].id.as_str();
        let broken = "[[rule]]\nmodel = \"retired\"";
        let file = paths.presets().join("broken.toml");
        io::fs::write_atomic(&file, broken.as_bytes(), io::fs::Access::Shared).unwrap();
        let remembered = || prefs::load(&paths).model;

        prefs::remember_model(&paths, "retired");
        // A list that could not be fetched does not say what is gone.
        first(&catalog(Some("offline")), &paths, ["retired", model]).unwrap();
        assert_eq!(remembered().as_deref(), Some("retired"));
        let (choice, gone) = first(&live, &paths, ["retired", "broken", "retired", model]).unwrap();
        assert_eq!(choice.id(), model);
        assert_eq!((remembered(), gone.len()), (None, 2));
        assert_eq!((gone[0].id.as_str(), &gone[0].problem), ("retired", &None));
        let problem = gone[1].problem.as_deref().unwrap();
        assert!(problem.contains("names model `retired`"), "{problem}");

        // A preset that is there is the user's to mend, so it stays chosen.
        prefs::remember_model(&paths, "broken");
        first(&live, &paths, ["broken", model]).unwrap();
        assert_eq!(remembered().as_deref(), Some("broken"));
        let err = first(&live, &paths, ["retired", "other"]).unwrap_err();
        assert!(err.to_string().contains("`retired`"), "{err}");
    }

    #[test]
    fn a_name_finds_a_model_else_a_preset_else_nothing() {
        let catalog = catalog(None);
        let model = catalog.models[0].id.clone();
        let presets = [preset::parsed(
            "cheap",
            &format!("[[rule]]\nmodel = \"{model}\""),
        )];
        let found = find(&catalog, &presets, &model).unwrap();
        assert!(found.preset().is_none());
        assert_eq!(found.id(), model);
        let found = find(&catalog, &presets, "cheap").unwrap();
        assert_eq!(found.id(), "cheap");
        assert_eq!(found.model().id, model);
        assert!(found.preset().is_some());
        let err = find(&catalog, &presets, "nope").unwrap_err();
        assert!(err.to_string().contains("unknown model `nope`"), "{err}");
    }
}

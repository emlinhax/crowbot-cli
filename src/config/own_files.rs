//! What the user keeps as files of their own, one each (presets, kinds of subagent): a folder of
//! TOML files, known by their names without `.toml`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;

use crate::text::template::fill;
use crate::{data, io};

static TEXT: LazyLock<Text> = data::load!("own_files.toml");
const EXTENSION: &str = "toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    unreadable: String,
}

pub struct OwnFile {
    pub id: String,
    pub path: PathBuf,
    /// What it holds, or why it could not be read.
    pub text: Result<String, String>,
}

/// The files in `dir`, by name; none when there is no such folder.
pub fn read(dir: &Path) -> Vec<OwnFile> {
    let entries = io::fs::list_dir(dir).unwrap_or_default();
    let mut files: Vec<OwnFile> = entries
        .into_iter()
        .filter(|e| !e.is_dir)
        .filter_map(|e| {
            let id = e.name.strip_suffix(&format!(".{EXTENSION}"))?.to_owned();
            let path = dir.join(&e.name);
            let text = io::fs::read_string(&path)
                .map_err(|e| fill(&TEXT.unreadable, &[("error", &e.to_string())]))
                .map(Option::unwrap_or_default);
            Some(OwnFile { id, path, text })
        })
        .collect();
    files.sort_by(|a, b| a.id.cmp(&b.id));
    files
}

/// Where the one called `id` is.
pub fn path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.{EXTENSION}"))
}

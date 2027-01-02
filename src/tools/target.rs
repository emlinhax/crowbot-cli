//! Where a path argument points, and what touching it needs permission for.
//! CEILING: resolved when the call is checked; a link swapped in before it runs is followed.
//! The upgrade is opening each component without following links (openat2 RESOLVE_BENEATH).

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use serde::Deserialize;

use crate::config::paths::Paths;
use crate::data;
use crate::io;
use crate::permission::catalog;
use crate::permission::gate::Ask;
use crate::text::template::fill;

pub static TEXT: LazyLock<Text> = data::load!("tools/target.toml");

/// What the path tools say about a path; `{path}` is always the path as shown.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Text {
    look_failed: String,
    tilde: String,
    stream: String,
    pub missing: String,
    pub is_dir: String,
    pub not_dir: String,
    pub read_failed: String,
    pub write_failed: String,
}

pub struct Target {
    /// The real path, with links resolved: what the tool reads or writes.
    pub path: PathBuf,
    /// Relative to the project with `/` separators when inside it, else absolute with `/`.
    /// This is what permission rules match and what the user sees.
    pub shown: String,
    pub outside: bool,
    /// The path as given is itself a symbolic link (`path` is where it leads).
    pub link: bool,
}

impl Target {
    /// What the path is, or why that cannot be told, in words for the model.
    pub fn kind(&self) -> Result<io::fs::Kind, String> {
        io::fs::kind(&self.path).map_err(|e| {
            fill(
                &TEXT.look_failed,
                &[("path", &self.shown), ("error", &e.to_string())],
            )
        })
    }
}

/// Links are followed before deciding inside or outside, so a link out of the project asks to
/// leave it and a link to `.env` is matched as `.env`.
pub fn resolve(paths: &Paths, raw: &str) -> Result<Target, String> {
    resolve_from(paths, &paths.project, raw)
}

/// `resolve`, for a path given from `dir`: a shell command's, whose shell may have moved.
pub fn resolve_from(paths: &Paths, dir: &Path, raw: &str) -> Result<Target, String> {
    let raw = msys_to_windows(raw.trim());
    let raw = Path::new(&raw);
    if raw.components().next() == Some(Component::Normal(std::ffi::OsStr::new("~"))) {
        return Err(TEXT.tilde.clone());
    }
    if cfg!(windows)
        && raw
            .components()
            .any(|c| matches!(c, Component::Normal(part) if part.to_string_lossy().contains(':')))
    {
        return Err(TEXT.stream.clone());
    }
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        dir.join(raw)
    };
    let link = io::fs::is_link(&joined);
    let path = io::fs::canonical(&joined);
    let (shown, outside) = show(&io::fs::canonical(&paths.project), &path);
    // crowbot's tmp dir holds the full output it pointed the model at; reading there is not
    // leaving the project (writes still meet the edit rules).
    let outside = outside && !path.starts_with(io::fs::canonical(&paths.tmp_dir()));
    Ok(Target {
        path,
        shown,
        outside,
        link,
    })
}

/// Where a search starts (`.` when no path is given), which must exist.
pub fn search_root(paths: &Paths, raw: Option<&str>) -> Result<Target, String> {
    let root = resolve(paths, raw.unwrap_or("."))?;
    match root.kind()? {
        io::fs::Kind::Missing => Err(fill(&TEXT.missing, &[("path", &root.shown)])),
        _ => Ok(root),
    }
}

/// This session's plan file, spelled as `target::resolve` spells it, so PLAN's lock matches the
/// write tool's ask.
pub fn plan_file(paths: &Paths, session: &str) -> String {
    let file = paths.plan_file(session);
    resolve(paths, &file.to_string_lossy()).map_or_else(|_| io::fs::slashed(&file), |t| t.shown)
}

/// How `path` is shown and matched, given the resolved project root, and whether it lies outside.
pub fn show(base: &Path, path: &Path) -> (String, bool) {
    match path.strip_prefix(base) {
        Ok(rel) if rel.as_os_str().is_empty() => (".".to_owned(), false),
        Ok(rel) => (io::fs::slashed(rel), false),
        Err(_) => (io::fs::slashed(path), true),
    }
}

/// The asks for `permission` on this target, plus leaving the project when it does.
pub fn asks(permission: &str, target: &Target) -> Vec<Ask> {
    let mut asks = vec![Ask::new(permission, target.shown.clone())];
    if target.outside {
        asks.push(Ask::new(
            catalog::EXTERNAL_DIRECTORY.name,
            target.shown.clone(),
        ));
    }
    asks
}

/// Git Bash hands out `/c/Users/...`; Windows wants `C:/Users/...`.
fn msys_to_windows(raw: &str) -> String {
    if cfg!(windows) {
        let bytes = raw.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b'/'
        {
            return format!("{}:{}", (bytes[1] as char).to_ascii_uppercase(), &raw[2..]);
        }
    }
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_in(project: &Path, raw: &str) -> Result<Target, String> {
        resolve(
            &Paths::at(project.join(".home"), project.to_path_buf()),
            raw,
        )
    }

    #[test]
    fn crowbots_tmp_dir_is_not_outside_though_it_shows_absolute() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::at(root.path().join("home"), root.path().join("proj"));
        let spill = paths.tmp_dir().join("bash-1.txt");
        let t = resolve(&paths, &spill.to_string_lossy()).unwrap();
        assert!(!t.outside, "{}", t.shown);
        assert!(t.shown.ends_with("/home/tmp/bash-1.txt"), "{}", t.shown);
        let beside = resolve(&paths, &paths.home.join("auth.json").to_string_lossy()).unwrap();
        assert!(beside.outside);
    }

    #[test]
    fn inside_paths_are_relative_and_outside_ones_absolute() {
        let project = std::env::temp_dir().join("proj");
        let t = resolve_in(&project, "src/../src/./main.rs").unwrap();
        assert_eq!(t.shown, "src/main.rs");
        assert!(!t.outside);
        let t = resolve_in(&project, "../other/x.txt").unwrap();
        assert!(t.outside);
        assert!(t.shown.ends_with("/other/x.txt"), "{}", t.shown);
        assert_eq!(asks("edit", &t).len(), 2);
        assert_eq!(resolve_in(&project, ".").unwrap().shown, ".");
    }

    #[test]
    fn a_leading_tilde_is_refused_not_taken_as_a_folder() {
        let project = std::env::temp_dir().join("proj");
        assert!(resolve_in(&project, "~/.bashrc").is_err());
        assert!(resolve_in(&project, "notes/~draft").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_before_deciding_inside_or_outside() {
        let root = tempfile::tempdir().unwrap();
        let (project, away) = (root.path().join("proj"), root.path().join("away"));
        for (file, text) in [(project.join(".env"), "KEY=1"), (away.join("x.txt"), "x")] {
            io::fs::write_atomic(&file, text.as_bytes(), io::fs::Access::Shared).unwrap();
        }
        std::os::unix::fs::symlink(away.join("x.txt"), project.join("file")).unwrap();
        std::os::unix::fs::symlink(&away, project.join("dir")).unwrap();
        std::os::unix::fs::symlink(project.join(".env"), project.join("notes")).unwrap();

        let file = resolve_in(&project, "file").unwrap();
        assert!(file.outside, "{}", file.shown);
        assert_eq!(file.path, io::fs::canonical(&away.join("x.txt")));
        let dir = resolve_in(&project, "dir/new.txt").unwrap();
        assert!(dir.outside, "{}", dir.shown);
        let alias = resolve_in(&project, "notes").unwrap();
        assert_eq!(alias.shown, ".env");
        assert!(!alias.outside);
    }

    #[cfg(windows)]
    #[test]
    fn msys_and_lowercase_drives_resolve_to_the_same_place() {
        let project = PathBuf::from(r"C:\Users\j\proj");
        assert_eq!(
            resolve_in(&project, "/c/Users/j/proj/a.rs").unwrap().shown,
            "a.rs"
        );
        assert_eq!(
            resolve_in(&project, r"c:\Users\j\proj\a.rs").unwrap().shown,
            "a.rs"
        );
        assert!(resolve_in(&project, "a.rs:hidden").is_err());
    }
}

use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::config::limits;
use crate::io;

/// Every location crowbot reads or writes, derived from two roots.
#[derive(Debug, Clone)]
pub struct Paths {
    /// `~/.crowbot`, or `CROWBOT_HOME`.
    pub home: PathBuf,
    /// The directory crowbot was started in.
    pub project: PathBuf,
}

impl Paths {
    pub fn resolve() -> anyhow::Result<Self> {
        let home = match io::env::var("CROWBOT_HOME") {
            Some(home) => PathBuf::from(home),
            None => io::env::home_dir()
                .context("no home directory; set CROWBOT_HOME")?
                .join(".crowbot"),
        };
        let project = io::env::current_dir().context("reading the current directory")?;
        Ok(Self::at(home, project))
    }

    pub fn at(home: PathBuf, project: PathBuf) -> Self {
        Self { home, project }
    }

    pub fn user_config(&self) -> PathBuf {
        self.home.join("config.toml")
    }

    pub fn project_config(&self) -> PathBuf {
        self.project.join(".crowbot").join("config.toml")
    }

    pub fn models_cache(&self) -> PathBuf {
        self.home.join("cache").join("models.json")
    }

    /// kuna's answers, one file each (`tools::decompile::cache`).
    pub fn decompile_cache(&self) -> PathBuf {
        self.home.join("cache").join("decompile")
    }

    /// zword's analysis store, shared by every call so re-analysis is skipped.
    pub fn zword_store(&self) -> PathBuf {
        self.home.join("cache").join("zword")
    }

    /// Full tool output too long to show, kept for the model to read.
    pub fn tmp_dir(&self) -> PathBuf {
        self.home.join("tmp")
    }

    /// Where PLAN mode writes this session's plan.
    pub fn plan_file(&self, session: &str) -> PathBuf {
        self.home.join("plans").join(format!("{session}.md"))
    }

    pub fn auth(&self) -> PathBuf {
        self.home.join("auth.json")
    }

    /// The forums the user added and the session cookies for the ones logged in.
    pub fn forums(&self) -> PathBuf {
        self.home.join("forums.json")
    }

    /// Project folders whose own config may loosen the settings.
    pub fn trusted(&self) -> PathBuf {
        self.home.join("trusted.json")
    }

    /// Which MCP servers found in other apps' settings the user chose to use, or not.
    pub fn mcp_choices(&self) -> PathBuf {
        self.home.join("mcp.json")
    }

    /// The model and effort the user last chose, remembered across sessions.
    pub fn prefs(&self) -> PathBuf {
        self.home.join("prefs.json")
    }

    /// The user's presets (src/models/preset.rs), one file each.
    pub fn presets(&self) -> PathBuf {
        self.home.join("presets")
    }

    /// Whether the user said no to installing, so they are not asked again.
    pub fn install_state(&self) -> PathBuf {
        self.home.join("install.json")
    }

    /// When the updater last looked, and news of an update for the next start.
    pub fn update_state(&self) -> PathBuf {
        self.home.join("update.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions").join(project_dir(&self.project))
    }

    /// Old slugs can be shared. Only open files whose session header names this project.
    pub(crate) fn legacy_sessions_dir(&self) -> PathBuf {
        self.home.join("sessions").join(slug(&self.project))
    }

    pub fn checkpoints_dir(&self) -> PathBuf {
        self.home
            .join("checkpoints")
            .join(project_hash(&self.project))
    }

    pub fn memory(&self) -> PathBuf {
        self.home
            .join("memory")
            .join(format!("{}.json", project_hash(&self.project)))
    }

    /// The shadow git that keeps work tree `work` as it was before each prompt changed it.
    pub fn snapshots_dir(&self, work: &Path) -> PathBuf {
        self.home.join("snapshots").join(project_dir(work))
    }
}

fn project_hash(path: &Path) -> String {
    crate::text::digest::sha256_hex(path.as_os_str().as_encoded_bytes())
}

// The underscore cannot occur in a legacy slug, even one that looks like a digest.
fn project_dir(path: &Path) -> String {
    format!("p_{}", project_hash(path))
}

fn slug(path: &Path) -> String {
    let text: String = path
        .display()
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let max = limits::get().session.slug_chars.value;
    text.trim_matches('-').chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_keys_use_the_whole_path_and_cannot_be_legacy_slugs() {
        let long = "a".repeat(limits::get().session.slug_chars.value);
        for (left, right) in [
            (format!("{long}/one"), format!("{long}/two")),
            ("a/b".into(), "a-b".into()),
            ("/".into(), "/日本語".into()),
        ] {
            let a = Paths::at("home".into(), left.into());
            let b = Paths::at(a.home.clone(), right.into());
            assert_eq!(a.legacy_sessions_dir(), b.legacy_sessions_dir());
            assert_ne!(a.sessions_dir(), b.sessions_dir());
            assert_ne!(a.snapshots_dir(&a.project), a.snapshots_dir(&b.project));
            assert_ne!(a.memory(), b.memory());
            let dir = a.sessions_dir();
            let key = dir.file_name().unwrap().to_str().unwrap();
            assert!(key.contains('_'));
            assert!(key.len() <= limits::get().session.slug_chars.value);
        }
    }

    #[test]
    fn memory_and_checkpoints_share_the_original_full_digest() {
        let paths = Paths::at("home".into(), "abc".into());
        let key = crate::text::digest::sha256_hex(b"abc");
        assert_eq!(
            paths.checkpoints_dir(),
            paths.home.join("checkpoints").join(&key)
        );
        assert_eq!(
            paths.memory(),
            paths.home.join("memory").join(format!("{key}.json"))
        );
    }

    #[test]
    fn slug_is_filesystem_safe() {
        assert_eq!(
            slug(Path::new(r"C:\Users\jacob\proj")),
            "C--Users-jacob-proj"
        );
        assert_eq!(slug(Path::new("/home/j/p.rs")), "home-j-p-rs");
    }
}

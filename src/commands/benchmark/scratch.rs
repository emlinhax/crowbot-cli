//! Never walk or recursively remove the shared scratch directory.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::io::fs::{self, Access, Appender};
use crate::session::entry::new_id;

pub(super) struct Scratch<'a> {
    dir: &'a Path,
    paths: Vec<PathBuf>,
}

impl<'a> Scratch<'a> {
    pub(super) fn new(dir: &'a Path) -> Self {
        Self {
            dir,
            paths: Vec::new(),
        }
    }

    pub(super) fn write(&mut self, extension: &str, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.dir.join(format!("benchmark-{}.{extension}", new_id()));
        let mut file = Appender::create(&path, Access::Private)?;
        self.paths.push(path.clone());
        file.append(bytes)?;
        Ok(path)
    }

    pub(super) fn clean(&mut self) -> Result<()> {
        while let Some(path) = self.paths.pop() {
            fs::remove(&path)?;
        }
        Ok(())
    }
}

// The command reports cleanup errors on success. Cover setup failures and cancellation too.
impl Drop for Scratch<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove(path);
        }
    }
}

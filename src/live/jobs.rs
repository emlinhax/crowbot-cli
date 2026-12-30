//! Shell commands the model started in the background, kept for the session so a later call can
//! read their output or stop them. Shared with subagents; dropped or cleared, every job is cancelled.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::io::proc::{Background, Ended};

pub struct Job {
    pub id: u32,
    pub command: String,
    pub log: PathBuf,
    background: Background,
}

impl Job {
    pub fn pid(&self) -> Option<u32> {
        self.background.pid
    }

    pub fn ended(&self) -> Option<Ended> {
        self.background.ended()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Ended>> {
        self.background.subscribe()
    }

    pub fn cancel(&self) {
        self.background.cancel();
    }
}

pub struct Jobs {
    next: Mutex<u32>,
    jobs: Mutex<BTreeMap<u32, Arc<Job>>>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            next: Mutex::new(0),
            jobs: Mutex::default(),
        }
    }
}

impl Jobs {
    /// Keeps `background` as job `id`, numbered from 1 per session.
    pub fn add(&self, command: String, log: PathBuf, background: Background) -> Arc<Job> {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        let id = *next;
        let job = Arc::new(Job {
            id,
            command,
            log,
            background,
        });
        self.jobs.lock().unwrap().insert(id, Arc::clone(&job));
        job
    }

    pub fn get(&self, id: u32) -> Option<Arc<Job>> {
        self.jobs.lock().unwrap().get(&id).cloned()
    }

    /// Every job, in id order.
    pub fn all(&self) -> Vec<Arc<Job>> {
        self.jobs.lock().unwrap().values().cloned().collect()
    }

    /// Stops every job and forgets them, as a fresh conversation does.
    pub fn clear(&self) {
        let taken = {
            let mut jobs = self.jobs.lock().unwrap();
            std::mem::take(&mut *jobs)
        };
        for job in taken.into_values() {
            job.cancel();
        }
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.clear();
    }
}

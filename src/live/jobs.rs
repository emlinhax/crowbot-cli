//! What works beside the conversation, in one numbered list that a run, its subagents and
//! `/jobs` share.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::io::clock;
use crate::live::lock::lock;

pub struct Job {
    /// Its number in this session, never given twice.
    pub id: u64,
    pub kind: Kind,
    /// What it is for, in the words it was started with.
    pub label: String,
    started: Instant,
    stop: CancellationToken,
}

pub enum Kind {
    Subagent { agent: String },
}

impl Job {
    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn running_for(&self) -> Duration {
        clock::instant().duration_since(self.started)
    }
}

#[derive(Default)]
pub struct Jobs {
    list: Mutex<List>,
}

#[derive(Default)]
struct List {
    jobs: Vec<Arc<Job>>,
    last: u64,
}

impl Jobs {
    /// Lists a job for as long as what this returns is kept; `stop` is what ends it.
    pub fn list(&self, kind: Kind, label: &str, stop: CancellationToken) -> Listed<'_> {
        let mut list = lock(&self.list);
        list.last += 1;
        let job = Arc::new(Job {
            id: list.last,
            kind,
            label: label.to_owned(),
            started: clock::instant(),
            stop,
        });
        list.jobs.push(job.clone());
        Listed { jobs: self, job }
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        lock(&self.list).jobs.clone()
    }

    pub fn get(&self, id: u64) -> Option<Arc<Job>> {
        self.all().into_iter().find(|job| job.id == id)
    }
}

/// A job's place in the list, given up when this is dropped.
pub struct Listed<'a> {
    jobs: &'a Jobs,
    job: Arc<Job>,
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        lock(&self.jobs.list)
            .jobs
            .retain(|job| job.id != self.job.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_is_listed_while_it_runs_and_its_number_is_never_given_again() {
        let jobs = Jobs::default();
        let subagent = || Kind::Subagent {
            agent: "explore".into(),
        };
        let stop = CancellationToken::new();
        let first = jobs.list(subagent(), "look", stop.clone());
        let second = jobs.list(subagent(), "look again", CancellationToken::new());
        jobs.get(1).unwrap().stop();
        assert!(stop.is_cancelled());
        drop(first);
        assert!(jobs.get(1).is_none());
        drop(second);
        let _third = jobs.list(subagent(), "once more", CancellationToken::new());
        let ids: Vec<u64> = jobs.all().iter().map(|job| job.id).collect();
        assert_eq!(ids, [3]);
    }
}

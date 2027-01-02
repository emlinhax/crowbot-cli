//! What works beside the conversation, in one numbered list that a run, its subagents, their
//! tools and `/jobs` share: subagents while they run, and background commands until the
//! conversation is over.
// CEILING: /undo leaves the commands its prompt started running, and does not put back what they
// change after that prompt's run ended. Upgrade: name the prompt in the job, and stop it there.

use std::io;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::Deserialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::config::limits;
use crate::data;
use crate::io::clock;
use crate::io::proc::{Ended, Started};
use crate::live::lock::lock;
use crate::live::printed::Printed;
use crate::text::template::fill;
use crate::text::units;

static TEXT: LazyLock<Text> = data::load!("jobs.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    running: String,
    exited: String,
    signal: String,
    stopped: String,
}

pub struct Job {
    /// Its number in this session, never given twice.
    pub id: u64,
    pub kind: Kind,
    /// What it is for, in the words it was started with; a command's is its line.
    pub label: String,
    started: Instant,
    stop: CancellationToken,
}

pub enum Kind {
    Subagent {
        agent: String,
        /// Its conversation, by name; two runs never write one file.
        session: String,
    },
    Command(Command),
}

/// A shell command in the background: what it printed, and how it ended once it has.
pub struct Command {
    pub printed: Mutex<Printed>,
    ended: watch::Sender<Option<(Ended, Duration)>>,
}

impl Command {
    fn has_ended(&self) -> bool {
        self.ended.borrow().is_some()
    }

    /// Waits until it has ended and its output is all in.
    pub async fn over(&self) {
        // The sender lives as long as `self`, so this only ends once it is so.
        let _ = self.ended.subscribe().wait_for(Option::is_some).await;
    }
}

impl Job {
    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn command(&self) -> Option<&Command> {
        match &self.kind {
            Kind::Command(command) => Some(command),
            Kind::Subagent { .. } => None,
        }
    }

    /// How it stands, in a few words.
    pub fn standing(&self) -> String {
        let ended = self.command().and_then(|c| *c.ended.borrow());
        let took = ended.map_or_else(|| self.age(), |(_, took)| took);
        let code = match ended {
            Some((Ended::Exited(Some(code)), _)) => code.to_string(),
            _ => String::new(),
        };
        let text = match ended.map(|(how, _)| how) {
            None => &TEXT.running,
            Some(Ended::Exited(Some(_))) => &TEXT.exited,
            Some(Ended::Exited(None)) => &TEXT.signal,
            Some(Ended::Cancelled | Ended::TimedOut) => &TEXT.stopped,
        };
        fill(text, &[("time", &units::span(took)), ("code", &code)])
    }

    fn age(&self) -> Duration {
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

impl List {
    fn add(&mut self, kind: Kind, label: &str, stop: CancellationToken) -> Arc<Job> {
        self.last += 1;
        let job = Arc::new(Job {
            id: self.last,
            kind,
            label: label.to_owned(),
            started: clock::instant(),
            stop,
        });
        self.jobs.push(job.clone());
        job
    }

    /// Makes room for one more command, by forgetting the one that ended longest ago if need be;
    /// `false` when `jobs.max` are running.
    fn has_room(&mut self) -> bool {
        let commands = self.jobs.iter().filter_map(|job| job.command());
        if commands.count() < limits::get().jobs.max.value {
            return true;
        }
        let over = |job: &Arc<Job>| job.command().is_some_and(Command::has_ended);
        let oldest = self.jobs.iter().position(over);
        oldest.map(|at| self.jobs.remove(at)).is_some()
    }
}

/// Why a command does not run in the background.
#[derive(Debug)]
pub enum NotStarted {
    /// `jobs.max` are running already.
    Full,
    Failed(io::Error),
}

impl Jobs {
    /// Lists a subagent at work in `session` for as long as what this returns is kept; `stop` is
    /// what ends it. `None` when one is at work there already.
    pub fn subagent(
        &self,
        agent: &str,
        session: &str,
        label: &str,
        stop: CancellationToken,
    ) -> Option<Listed<'_>> {
        let mut list = lock(&self.list);
        let there =
            |job: &Arc<Job>| matches!(&job.kind, Kind::Subagent { session: s, .. } if s == session);
        if list.jobs.iter().any(there) {
            return None;
        }
        let kind = Kind::Subagent {
            agent: agent.to_owned(),
            session: session.to_owned(),
        };
        let job = list.add(kind, label, stop);
        Some(Listed { jobs: self, job })
    }

    /// Runs the command `start` starts beside the conversation, what it prints going to `printed`.
    pub fn command(
        &self,
        label: &str,
        printed: Printed,
        start: impl FnOnce() -> io::Result<Started>,
    ) -> Result<Arc<Job>, NotStarted> {
        let mut list = lock(&self.list);
        if !list.has_room() {
            return Err(NotStarted::Full);
        }
        let started = start().map_err(NotStarted::Failed)?;
        let command = Command {
            printed: Mutex::new(printed),
            ended: watch::Sender::new(None),
        };
        let job = list.add(Kind::Command(command), label, CancellationToken::new());
        let followed = job.clone();
        tokio::spawn(async move {
            let Some(command) = followed.command() else {
                return;
            };
            let mut keep = |chunk: &[u8]| lock(&command.printed).take(chunk);
            let how = started.follow(&followed.stop, &mut keep).await;
            command.ended.send_replace(Some((how, followed.age())));
        });
        Ok(job)
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        lock(&self.list).jobs.clone()
    }

    pub fn get(&self, id: u64) -> Option<Arc<Job>> {
        self.all().into_iter().find(|job| job.id == id)
    }

    /// Stops and forgets every command, since their conversation is over; returns those that were
    /// still running.
    pub fn stop_commands(&self) -> Vec<Arc<Job>> {
        let mut list = lock(&self.list);
        let (commands, others) = std::mem::take(&mut list.jobs)
            .into_iter()
            .partition::<Vec<_>, _>(|job| job.command().is_some());
        list.jobs = others;
        let running = |job: &Arc<Job>| job.command().is_some_and(|c| !c.has_ended());
        let running: Vec<Arc<Job>> = commands.into_iter().filter(running).collect();
        running.iter().for_each(|job| job.stop());
        running
    }

    /// `stop_commands`, waiting until none is left running: crowbot is about to exit.
    pub async fn end(&self) {
        let stopped = self.stop_commands();
        join_all(
            stopped
                .iter()
                .filter_map(|job| job.command())
                .map(Command::over),
        )
        .await;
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
    fn a_subagent_is_listed_while_it_runs_and_its_number_is_never_given_again() {
        let jobs = Jobs::default();
        let stop = CancellationToken::new();
        let start = |session: &str, stop| jobs.subagent("explore", session, "look", stop);
        let first = start("a", stop.clone()).unwrap();
        let second = start("b", CancellationToken::new()).unwrap();
        assert!(start("b", CancellationToken::new()).is_none());
        jobs.get(1).unwrap().stop();
        assert!(stop.is_cancelled());
        drop(first);
        assert!(jobs.get(1).is_none());
        drop(second);
        let _third = start("b", CancellationToken::new()).unwrap();
        let ids: Vec<u64> = jobs.all().iter().map(|job| job.id).collect();
        assert_eq!(ids, [3]);
    }
}

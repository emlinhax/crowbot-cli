use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, oneshot};
use tokio::task::JoinHandle;

use super::{AmbiguousDiagnostics, Client, Query};
use crate::config::limits;
use crate::io::proc::{self, group};

#[derive(PartialEq)]
struct Key {
    root: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    options: Value,
    wait_for_quiescence: bool,
}

type Slot = Arc<AsyncMutex<Option<Idle>>>;

pub(crate) struct Pool {
    slots: Mutex<VecDeque<(Key, Slot)>>,
    permits: Semaphore,
    capacity: usize,
}

impl Default for Pool {
    fn default() -> Self {
        Self::new(limits::get().tools.lsp_servers.value)
    }
}

impl Pool {
    fn new(capacity: usize) -> Self {
        Self {
            slots: Mutex::default(),
            permits: Semaphore::new(capacity),
            capacity,
        }
    }

    fn slot(&self, key: Key) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = if let Some(i) = slots.iter().position(|(k, _)| *k == key) {
            slots.remove(i).unwrap().1
        } else {
            if slots.len() == self.capacity {
                // Every borrower (even one queued on a busy server) holds a permit. Our own
                // permit guarantees there is at least one unborrowed slot when full.
                let i = slots
                    .iter()
                    .position(|(_, slot)| Arc::strong_count(slot) == 1)
                    .unwrap();
                slots.remove(i);
            }
            Slot::default()
        };
        slots.push_back((key, slot.clone()));
        slot
    }

    pub(crate) async fn run(&self, program: &Path, query: Query<'_>) -> Result<Value> {
        let key = Key {
            root: std::fs::canonicalize(query.root)?,
            program: program.to_owned(),
            args: query.server.args.clone(),
            options: query.server.options.clone(),
            wait_for_quiescence: query.server.wait_for_quiescence,
        };
        let _permit = self.permits.acquire().await?;
        let slot = self.slot(key);
        let mut guard = slot.lock().await;
        // Own the tree outside the cache across every await. Cancellation or failure drops it
        // before releasing the slot, so the next caller never inherits a partial exchange.
        let mut previous = match guard.take() {
            Some(idle) => idle.wake().await,
            None => None,
        };
        loop {
            let reused = previous.is_some();
            let (process, mut client) = match previous.take() {
                Some(pair) => pair,
                None => Process::start(program, &query)?,
            };
            match client.execute(&query).await {
                Ok(result) => {
                    if client.close(&query.uri).await.is_ok() {
                        *guard = Some(Idle::new(process, client));
                    }
                    return Ok(result);
                }
                // A cached server can exit between try_wait and our next write. Only retry a
                // lost connection or an unversioned push, never an actual JSON-RPC rejection.
                Err(e)
                    if reused && (e.is::<std::io::Error>() || e.is::<AmbiguousDiagnostics>()) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

struct Process {
    _tree: group::Tree,
    child: Child,
}

impl Process {
    fn start(program: &Path, query: &Query<'_>) -> Result<(Self, Client<ChildStdin>)> {
        let mut command = proc::async_command(program, &[], &[]);
        command
            .args(&query.server.args)
            .current_dir(query.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        group::contain(&mut command);
        let mut child = command.spawn()?;
        let tree = group::Tree::adopt(&child)?;
        let reader = BufReader::new(child.stdout.take().expect("piped stdout"));
        let writer = child.stdin.take().expect("piped stdin");
        Ok((Self { _tree: tree, child }, Client::new(reader, writer)))
    }
}

/// Drain idle output and answer server requests so the next didOpen cannot deadlock on full
/// pipes. Only the pipes move into the task: dropping the pool still kills the tree immediately.
struct Idle {
    process: Process,
    resume: oneshot::Sender<()>,
    reader: JoinHandle<Option<Client<ChildStdin>>>,
}

impl Idle {
    fn new(process: Process, mut client: Client<ChildStdin>) -> Self {
        let (resume, mut wake) = oneshot::channel();
        let reader = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    ready = &mut wake => return ready.ok().map(|()| client),
                    msg = client.reader.next() => msg?.ok()?,
                };
                client.answer(&msg).await.ok()?;
            }
        });
        Self {
            process,
            resume,
            reader,
        }
    }

    async fn wake(mut self) -> Option<(Process, Client<ChildStdin>)> {
        if self.process.child.try_wait().ok()?.is_some() {
            return None;
        }
        self.resume.send(()).ok()?;
        Some((self.process, self.reader.await.ok()??))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pool_evicts_only_unborrowed_slots() {
        let pool = Pool::new(2);
        let key = |root: &str, arg: &str| Key {
            root: root.into(),
            program: "fake".into(),
            args: vec![arg.into()],
            options: Value::Null,
            wait_for_quiescence: false,
        };
        let busy = pool.slot(key("one", "a"));
        let cold = Arc::downgrade(&pool.slot(key("two", "a")));
        let other = pool.slot(key("one", "b"));
        assert!(cold.upgrade().is_none());
        assert!(!Arc::ptr_eq(&busy, &other));
        assert!(Arc::ptr_eq(&busy, &pool.slot(key("one", "a"))));
    }
}

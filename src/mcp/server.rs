//! One MCP server through a session: how it stands, and starting it again once it has stopped, at
//! most `mcp.restarts` times.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::{Note, State};
use crate::config::limits;
use crate::live::lock::lock;
use crate::mcp::protocol::{CallResult, DATA, ToolInfo};
use crate::mcp::running::{Failed, Running};
use crate::mcp::why::Why;
use crate::text::template::fill;

/// Starts it, the first time and again.
pub type Start = Box<dyn Fn() -> BoxFuture<'static, Result<Running, Why>> + Send + Sync>;

pub struct Server {
    pub name: String,
    start: Start,
    now: Mutex<Now>,
    /// How often it was started again; held meanwhile, so calls that find it gone together start
    /// it once.
    restarts: tokio::sync::Mutex<usize>,
}

enum Now {
    Starting,
    /// Started, though it may have stopped since: the next call finds out.
    Running(Arc<Running>),
    /// It never ran: why.
    Failed(Why),
    /// It stopped for good: why, and its last run, whose tools stay listed.
    Stopped(String, Arc<Running>),
}

/// What a call came to.
pub struct Called {
    pub answer: Result<CallResult, String>,
    /// The server was started again on the way, so whatever it held open is gone.
    pub again: bool,
    /// What the user hears of the server, from the one call that found it so.
    pub note: Option<Note>,
}

impl Called {
    fn answered(answer: Result<CallResult, String>) -> Self {
        Self {
            answer,
            again: false,
            note: None,
        }
    }
}

impl Server {
    pub fn new(name: &str, start: Start) -> Self {
        Self {
            name: name.to_owned(),
            start,
            now: Mutex::new(Now::Starting),
            restarts: tokio::sync::Mutex::new(0),
        }
    }

    /// Starts it for the first time.
    pub async fn start(&self) {
        let started = (self.start)().await;
        *lock(&self.now) = match started {
            Ok(running) => Now::Running(Arc::new(running)),
            Err(why) => Now::Failed(why),
        };
    }

    /// How it stands, for /status.
    pub fn state(&self) -> State {
        match &*lock(&self.now) {
            Now::Running(running) if !running.stopped() => State::Running {
                tools: running.tools().len(),
            },
            Now::Running(_) | Now::Stopped(..) => State::Stopped,
            Now::Failed(why) => State::Failed(why.clone()),
            Now::Starting => State::Starting,
        }
    }

    /// The tools it offers; none until it has run.
    pub fn tools(&self) -> Vec<ToolInfo> {
        self.latest().map_or_else(Vec::new, |r| r.tools())
    }

    /// Asks for its tools again if it has said they changed.
    pub async fn relist(&self) {
        if let Ok(running) = self.running() {
            running.relist().await;
        }
    }

    /// Its run now, or its last one; `None` until it has run.
    pub fn latest(&self) -> Option<Arc<Running>> {
        match &*lock(&self.now) {
            Now::Running(run) | Now::Stopped(_, run) => Some(Arc::clone(run)),
            Now::Failed(_) | Now::Starting => None,
        }
    }

    /// Calls its tool `tool`, by the server's name for it; `read_only` when the call was let
    /// through as one that changes nothing. A server that has stopped is started again, and the
    /// call made again if that can neither do a thing twice nor do more than was let through.
    pub async fn call(&self, tool: &str, read_only: bool, arguments: Value) -> Called {
        let running = match self.running() {
            Ok(running) => running,
            Err(why) => return Called::answered(Err(why)),
        };
        let (why, sent) = match running.call(tool, arguments.clone()).await {
            Err(Failed::Stopped { why, sent }) => (why, sent),
            answer => return Called::answered(answer.map_err(Failed::why)),
        };
        let (again, note) = self.start_again(&running, &why).await;
        let again = match again {
            Ok(again) => again,
            Err(why) => {
                return Called {
                    note,
                    ..Called::answered(Err(why))
                };
            }
        };
        // Read off the server as it is now: another version may have started.
        let listed = again.tools().into_iter().find(|t| t.name == tool);
        let answer = match listed.map(|t| t.annotations.read_only) {
            Some(reads) if reads || !(sent || read_only) => {
                again.call(tool, arguments).await.map_err(Failed::why)
            }
            _ if sent => Err(fill(&DATA.text.unsure, &[("why", &why.line)])),
            _ => Err(fill(&DATA.text.changed, &[("tool", tool)])),
        };
        Called {
            answer,
            again: true,
            note,
        }
    }

    /// Starts it again after its run `gone` stopped because of `why`, unless another call has:
    /// the run to go on with or why there is none, and what the user hears of it.
    async fn start_again(
        &self,
        gone: &Arc<Running>,
        why: &Why,
    ) -> (Result<Arc<Running>, String>, Option<Note>) {
        let mut restarts = self.restarts.lock().await;
        match self.running() {
            Ok(now) if Arc::ptr_eq(&now, gone) => {}
            settled => return (settled, None),
        }
        gone.stop().await;
        let text = &DATA.text;
        let started = match *restarts < limits::get().mcp.restarts.value {
            true => (self.start)().await.map(Arc::new).map_err(|error| {
                let vars = [("why", why.line.as_str()), ("error", &error.line)];
                Why {
                    line: fill(&text.not_again, &vars),
                    printed: error.printed.or_else(|| why.printed.clone()),
                }
            }),
            false => Err(why.clone()),
        };
        let (now, words, why) = match &started {
            Ok(running) => {
                *restarts += 1;
                (Now::Running(running.clone()), &text.started_again, why)
            }
            // Trying at every call would hold each one up for as long as a start may take.
            Err(why) => (
                Now::Stopped(why.line.clone(), gone.clone()),
                &text.stopped,
                why,
            ),
        };
        *lock(&self.now) = now;
        let note = Note::of(&self.name, words, why);
        (started.map_err(|why| why.line), Some(note))
    }

    pub async fn stop(&self) {
        if let Ok(running) = self.running() {
            running.stop().await;
        }
    }

    /// Its run, or why it has none.
    fn running(&self) -> Result<Arc<Running>, String> {
        match &*lock(&self.now) {
            Now::Running(running) => Ok(Arc::clone(running)),
            Now::Failed(Why { line: why, .. }) | Now::Stopped(why, _) => Err(why.clone()),
            Now::Starting => Err(DATA.text.starting.clone()),
        }
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::mcp::running::testing::played;
    pub use crate::mcp::running::testing::{Played, said};

    /// A server named `name`, each of its runs offering `tools` and answering calls as `answer`
    /// does, given which run it is (0 is the first) and the call's params.
    pub async fn playing(
        name: &str,
        tools: Vec<ToolInfo>,
        answer: impl Fn(usize, &Value) -> Played + Clone + Send + Sync + 'static,
    ) -> Server {
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let start = move || {
            let run = runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = answer.clone();
            let running = played(tools.clone(), move |params| answer(run, params));
            let running: BoxFuture<'static, _> = Box::pin(async move { Ok(running) });
            running
        };
        let server = Server::new(name, Box::new(start));
        server.start().await;
        server
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::testing::{Played, playing, said};
    use super::*;
    use crate::mcp::running::testing::stopped;

    fn tool(name: &str, read_only: bool) -> ToolInfo {
        let info = json!({"name": name, "annotations": {"readOnlyHint": read_only}});
        serde_json::from_value(info).unwrap()
    }

    /// Dies at the first call of its first run, and answers with the run it is after that.
    async fn dies_once(read_only: bool) -> Server {
        playing("fake", vec![tool("t", read_only)], |run, _| match run {
            0 => Played::Dies,
            _ => Played::Answer(said(&format!("run {run}"))),
        })
        .await
    }

    /// Has stopped since its tool, one that writes, was listed; its next run answers.
    async fn stopped_since() -> Server {
        let tools = vec![tool("t", false)];
        let server = playing("fake", tools.clone(), |run, _| {
            Played::Answer(said(&format!("run {run}")))
        })
        .await;
        *lock(&server.now) = Now::Running(Arc::new(stopped(tools)));
        server
    }

    fn text(called: &Called) -> String {
        match &called.answer {
            Ok(answer) => answer.content[0]["text"].as_str().unwrap().to_owned(),
            Err(why) => why.clone(),
        }
    }

    #[tokio::test]
    async fn a_read_cut_off_by_a_stop_is_made_again_and_a_write_is_not() {
        let read = dies_once(true).await.call("t", true, json!({})).await;
        assert_eq!(text(&read), "run 1");
        assert!(read.again);
        let note = read.note.unwrap().note;
        assert!(
            note.contains("fake stopped and was started again"),
            "{note}"
        );

        let server = dies_once(false).await;
        let write = server.call("t", false, json!({})).await;
        assert!(
            text(&write).contains("may or may not have"),
            "{}",
            text(&write)
        );
        assert!(write.again && write.note.is_some());
        let next = server.call("t", false, json!({})).await;
        assert_eq!(text(&next), "run 1");
        assert!(!next.again && next.note.is_none());
    }

    #[tokio::test]
    async fn a_write_that_never_went_out_is_made_on_the_new_run() {
        let called = stopped_since().await.call("t", false, json!({})).await;
        assert_eq!(text(&called), "run 1");
        assert!(called.again);
    }

    #[tokio::test]
    async fn a_call_let_through_as_reading_is_not_made_once_its_tool_writes() {
        // Its server says now that the tool changes things, which nobody has allowed.
        let called = stopped_since().await.call("t", true, json!({})).await;
        assert!(
            text(&called).contains("t is no longer"),
            "{}",
            text(&called)
        );
    }

    #[tokio::test]
    async fn calls_that_find_it_gone_together_start_it_once() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let server = playing("fake", vec![tool("t", true)], |run, _| match run {
            0 => {
                // Dies once both calls have reached it.
                match CALLS.fetch_add(1, Ordering::SeqCst) {
                    0 => Played::Silent,
                    _ => Played::Dies,
                }
            }
            _ => Played::Answer(said(&format!("run {run}"))),
        })
        .await;
        let (a, b) = tokio::join!(
            server.call("t", true, json!({})),
            server.call("t", true, json!({}))
        );
        assert_eq!((text(&a), text(&b)), ("run 1".into(), "run 1".into()));
        assert_eq!(
            usize::from(a.note.is_some()) + usize::from(b.note.is_some()),
            1
        );
    }

    #[tokio::test]
    async fn one_that_keeps_stopping_is_left_stopped_and_said_so_once() {
        let server = playing("fake", vec![tool("t", false)], |_, _| Played::Dies).await;
        for _ in 0..limits::get().mcp.restarts.value {
            let called = server.call("t", false, json!({})).await;
            assert!(called.again);
        }
        let last = server.call("t", false, json!({})).await;
        assert!(!last.again);
        assert!(last.note.unwrap().note.contains("fail from here on"));
        let after = server.call("t", false, json!({})).await;
        assert!(after.answer.is_err() && after.note.is_none());
        assert!(matches!(server.state(), State::Stopped));
        assert_eq!(server.tools().len(), 1);
    }
}

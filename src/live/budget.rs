//! What requests cost, and the caps `[budget]` puts on it. Subagents share the meter, so what
//! they spend counts and a cap stops them too.
// CEILING: a request's cost is known once its reply is in, so the replies under way when a cap is
// reached go past it. Upgrade: hold back each request's likely cost while it runs.

use std::sync::Mutex;

use serde::{Deserialize, Deserializer};

/// The `[budget]` settings, in millionths of a dollar. A cap that is not set is no cap.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    #[serde(default, rename = "task_usd", deserialize_with = "micros")]
    pub task: Option<u64>,
    #[serde(default, rename = "session_usd", deserialize_with = "micros")]
    pub session: Option<u64>,
    /// The share of a cap at which the user is told, in percent.
    pub warn_pct: u64,
}

fn micros<'de, D: Deserializer<'de>>(from: D) -> Result<Option<u64>, D::Error> {
    let micros = (f64::deserialize(from)? * 1e6).round();
    // Up to a billion dollars, so adding caps up never overflows.
    if (1.0..=1e15).contains(&micros) {
        Ok(Some(micros as u64))
    } else {
        Err(serde::de::Error::custom(
            "a cap is a number of dollars above 0",
        ))
    }
}

/// What a cap counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    /// One prompt and all it starts.
    Task,
    /// From when crowbot starts until it quits.
    Session,
}

struct Cap {
    span: Span,
    limit: u64,
    /// What had been spent when the span began.
    from: u64,
    /// `limit`, and more once the user said to go on.
    allowed: u64,
    warned: bool,
}

/// How a cap stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Standing {
    pub span: Span,
    pub spent: u64,
    pub allowed: u64,
    pub limit: u64,
}

#[derive(Default)]
struct State {
    spent: u64,
    caps: Vec<Cap>,
    refused: bool,
}

impl State {
    fn standing(&self, cap: &Cap) -> Standing {
        Standing {
            span: cap.span,
            spent: self.spent - cap.from,
            allowed: cap.allowed,
            limit: cap.limit,
        }
    }
}

#[derive(Default)]
pub struct Meter {
    state: Mutex<State>,
    warn_pct: u64,
    /// Held while the user is asked, so runs at a cap together ask once.
    pub asking: tokio::sync::Mutex<()>,
}

impl Meter {
    pub fn new(budget: &Budget) -> Self {
        let caps = [(Span::Task, budget.task), (Span::Session, budget.session)];
        let caps = caps.into_iter().filter_map(|(span, limit)| {
            let limit = limit?;
            Some(Cap {
                span,
                limit,
                from: 0,
                allowed: limit,
                warned: false,
            })
        });
        Self {
            state: Mutex::new(State {
                caps: caps.collect(),
                ..State::default()
            }),
            warn_pct: budget.warn_pct.min(100),
            asking: tokio::sync::Mutex::default(),
        }
    }

    /// All that was spent, in millionths of a dollar.
    pub fn spent(&self) -> u64 {
        self.state.lock().unwrap().spent
    }

    pub fn charge(&self, micros: u64) {
        self.state.lock().unwrap().spent += micros;
    }

    /// A new prompt: its cap starts over, and a cap turned down before is asked about again.
    pub fn begin_task(&self) {
        let mut state = self.state.lock().unwrap();
        state.refused = false;
        let spent = state.spent;
        for cap in state.caps.iter_mut().filter(|c| c.span == Span::Task) {
            (cap.from, cap.allowed, cap.warned) = (spent, cap.limit, false);
        }
    }

    /// A cap that lets no further request out.
    pub fn reached(&self) -> Option<Standing> {
        let state = self.state.lock().unwrap();
        let mut standings = state.caps.iter().map(|cap| state.standing(cap));
        standings.find(|s| s.spent >= s.allowed)
    }

    /// The caps now past `warn_pct`, each told of once.
    pub fn nearly(&self) -> Vec<Standing> {
        let mut state = self.state.lock().unwrap();
        let spent = state.spent;
        let mut near = Vec::new();
        for cap in state.caps.iter_mut().filter(|c| !c.warned) {
            let left = cap.limit * (100 - self.warn_pct) / 100;
            if spent - cap.from >= cap.allowed - left {
                cap.warned = true;
                near.push(cap.span);
            }
        }
        let caps = state.caps.iter().filter(|c| near.contains(&c.span));
        caps.map(|cap| state.standing(cap)).collect()
    }

    /// The user said to go on: `span` may cost its limit again from here.
    pub fn allow_more(&self, span: Span) {
        let mut state = self.state.lock().unwrap();
        let spent = state.spent;
        for cap in state.caps.iter_mut().filter(|c| c.span == span) {
            cap.allowed = spent - cap.from + cap.limit;
            cap.warned = false;
        }
    }

    /// The user said to stop: nothing more goes out for this prompt.
    pub fn refuse(&self) {
        self.state.lock().unwrap().refused = true;
    }

    pub fn refused(&self) -> bool {
        self.state.lock().unwrap().refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(text: &str) -> Meter {
        Meter::new(&toml::from_str(&format!("{text}\nwarn_pct = 80")).unwrap())
    }

    #[test]
    fn a_prompts_cap_starts_over_and_the_sessions_does_not() {
        let meter = meter("task_usd = 1\nsession_usd = 1.5");
        meter.charge(1_000_000);
        assert_eq!(meter.reached().map(|s| s.span), Some(Span::Task));
        meter.begin_task();
        assert!(meter.reached().is_none());
        meter.charge(500_000);
        let reached = meter.reached().unwrap();
        assert_eq!((reached.span, reached.spent), (Span::Session, 1_500_000));
        meter.allow_more(Span::Session);
        assert!(meter.reached().is_none());
        meter.charge(1_500_000);
        meter.begin_task();
        assert_eq!(meter.reached().unwrap().allowed, 3_000_000);
    }

    #[test]
    fn it_warns_once_near_each_cap_and_again_after_a_yes() {
        let meter = meter("task_usd = 1.0");
        meter.charge(790_000);
        assert!(meter.nearly().is_empty());
        meter.charge(10_000);
        assert_eq!(meter.nearly().len(), 1);
        assert!(meter.nearly().is_empty());
        meter.charge(400_000);
        meter.allow_more(Span::Task);
        assert!(meter.nearly().is_empty());
        meter.charge(800_000);
        assert_eq!(meter.nearly()[0].allowed, 2_200_000);
    }

    #[test]
    fn a_cap_of_nothing_is_an_error_and_none_is_no_cap() {
        for wrong in ["task_usd = 0", "session_usd = -1", "task_usd = inf"] {
            let parsed = toml::from_str::<Budget>(&format!("{wrong}\nwarn_pct = 80"));
            assert!(parsed.is_err(), "{wrong}");
        }
        let meter = meter("");
        meter.charge(u64::MAX);
        assert!(meter.reached().is_none() && meter.nearly().is_empty());
    }
}

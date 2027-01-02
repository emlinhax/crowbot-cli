use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use jiff::Timestamp;
use serde::Deserialize;

use super::{Command, Ctx, Effect, Outcome, Scope, Spec};
use crate::api::account::{self, Me, Usage};
use crate::api::endpoints;
use crate::api::error::ApiError;
use crate::config::limits;
use crate::text::template::fill;
use crate::text::units::{self, Plural};
use crate::{data, io};

static SPEC: LazyLock<Spec> = super::spec!("account");
static TEXT: LazyLock<Text> = data::load!("commands/account.toml", "text");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    balance: String,
    plan: String,
    until: String,
    refill: String,
    fallback_off: String,
    cannot_spend: String,
    covers: String,
    next: String,
    date: String,
    usage: String,
    usage_model: String,
    requests: Plural,
}

pub struct Account;

impl Command for Account {
    fn spec(&self) -> &Spec {
        &SPEC
    }

    fn run<'a>(
        &'a self,
        cx: &'a Ctx<'a>,
        args: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Outcome>> {
        Box::pin(async move {
            cx.no_args(&SPEC, args)?;
            if !cx.app.api.has_key() {
                return Err(ApiError::not_logged_in().into());
            }
            if cx.scope == Scope::Session {
                return Ok(Effect::Account.into());
            }
            let (api, days) = (&cx.app.api, limits::get().account.usage_days.value);
            let (me, usage) = tokio::try_join!(account::me(api), account::usage(api, days))?;
            let mut lines = vec![standing(&me)];
            lines.extend(plan_lines(&me));
            lines.push(String::new());
            lines.extend(usage_lines(&usage));
            Ok((lines.join("\n") + "\n").into())
        })
    }
}

/// Where the account stands, in one sentence or a few: balance, plan, and what stops it.
pub fn standing(me: &Me) -> String {
    let mut out = fill(
        &TEXT.balance,
        &[("balance", &units::usd_micros(me.balance_microdollars))],
    );
    if let Some(pass) = &me.pass {
        // CEILING: `refills` is crowbot's own English phrase. Upgrade: word `full_in_s` here
        // once the words are localised.
        let refill = match &pass.refills {
            Some(refills) => fill(&TEXT.refill, &[("refills", refills)]),
            None => String::new(),
        };
        let until = match pass.ends_at {
            Some(at) => fill(&TEXT.until, &[("date", &date(at))]),
            None => String::new(),
        };
        out.push_str(&fill(
            &TEXT.plan,
            &[
                ("plan", &pass.label),
                ("until", &until),
                ("pct", &pass.pct().to_string()),
                ("refill", &refill),
            ],
        ));
        if me.spend_balance_when_dry == Some(false) {
            out.push_str(&TEXT.fallback_off);
        }
    }
    if !me.can_spend {
        out.push(' ');
        out.push_str(&cannot_spend());
    }
    out
}

/// The window's spend and requests, then the models that spent most.
// CEILING: one window and the top models only; the request log (/api/me/usage/log) is unused.
// Upgrade: a Usage stage over it, paged, if people want it outside the web statement.
pub fn usage_lines(usage: &Usage) -> Vec<String> {
    let spent: f64 = usage.models.iter().map(|m| m.spent_usd).sum();
    let requests: u64 = usage.models.iter().map(|m| m.requests).sum();
    let count = |n: u64| TEXT.requests.of(usize::try_from(n).unwrap_or(usize::MAX));
    let mut lines = vec![fill(
        &TEXT.usage,
        &[
            ("days", &usage.days.to_string()),
            ("spent", &units::usd(spent)),
            ("requests", &count(requests)),
        ],
    )];
    let shown = limits::get().account.usage_models.value;
    lines.extend(usage.models.iter().take(shown).map(|m| {
        fill(
            &TEXT.usage_model,
            &[
                ("label", &m.label),
                ("spent", &units::usd(m.spent_usd)),
                ("requests", &count(m.requests)),
            ],
        )
    }));
    lines
}

/// What the plan covers and what follows it, a line each; none without a plan.
pub fn plan_lines(me: &Me) -> Vec<String> {
    let Some(pass) = &me.pass else {
        return Vec::new();
    };
    let models = pass.covers.join(", ");
    let covers = (!models.is_empty()).then(|| fill(&TEXT.covers, &[("models", &models)]));
    let next = pass.next.as_ref().map(|next| {
        let vars = [
            ("plan", next.label.as_str()),
            ("date", &date(next.starts_at)),
        ];
        fill(&TEXT.next, &vars)
    });
    covers.into_iter().chain(next).collect()
}

fn date(at: Timestamp) -> String {
    io::clock::local(at, &TEXT.date)
}

/// That the account cannot spend, and where to fix it.
pub fn cannot_spend() -> String {
    endpoints::named(&TEXT.cannot_spend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::account::{NextPass, Pass};

    fn funded() -> Me {
        Me {
            balance_microdollars: 12_300_000,
            can_spend: true,
            ..Me::default()
        }
    }

    fn pro(allowance_bp: u32, refills: Option<&str>) -> Option<Pass> {
        Some(Pass {
            label: "Pro".into(),
            allowance_bp,
            refills: refills.map(str::to_owned),
            ..Pass::default()
        })
    }

    #[test]
    fn a_plan_says_when_it_ends_what_it_covers_and_what_follows() {
        // Noon, so the day is the same wherever this runs.
        let noon = |day: &str| format!("{day}T12:00:00Z").parse().unwrap();
        let me = Me {
            pass: Some(Pass {
                ends_at: Some(noon("2026-11-01")),
                covers: vec!["crow-2".into(), "glm-5.4".into()],
                next: Some(NextPass {
                    label: "Max".into(),
                    starts_at: noon("2026-11-01"),
                }),
                ..pro(10_000, None).unwrap()
            }),
            ..funded()
        };
        assert_eq!(
            standing(&me),
            "Balance $12.30. Plan Pro until 2026-11-01: 100% of its allowance left."
        );
        assert_eq!(
            plan_lines(&me),
            [
                "It covers crow-2, glm-5.4.",
                "Plan Max follows on 2026-11-01."
            ]
        );
        assert!(plan_lines(&funded()).is_empty());
    }

    #[test]
    fn it_says_the_balance_the_plan_and_what_stops_spending() {
        assert_eq!(standing(&funded()), "Balance $12.30.");
        let full = Me {
            pass: pro(10_000, None),
            ..funded()
        };
        assert_eq!(
            standing(&full),
            "Balance $12.30. Plan Pro: 100% of its allowance left."
        );
        let partial = Me {
            pass: pro(6_399, Some("3 hours")),
            spend_balance_when_dry: Some(false),
            ..funded()
        };
        let text = standing(&partial);
        assert!(
            text.starts_with("Balance $12.30. Plan Pro: 63% of its allowance left, full in 3 hours. Balance fallback is off"),
            "{text}"
        );
        let dry = Me {
            can_spend: false,
            balance_microdollars: 0,
            ..funded()
        };
        let text = standing(&dry);
        assert!(
            text.starts_with("Balance $0.00. The account cannot spend yet"),
            "{text}"
        );
        assert!(!text.contains('{'), "{text}");
    }
}

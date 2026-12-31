//! The crowbot key on this machine: `CROWBOT_API_KEY`, else `~/.crowbot/auth.json`.

use anyhow::Context;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::api::Api;
use crate::api::account::{self, Me};
use crate::api::error::ApiError;
use crate::api::pair::{self, Started};
use crate::api::signup;
use crate::config::paths::Paths;
use crate::conversation::error::ErrorInfo;
use crate::io::{self, fs::Access};
use crate::text::shorten;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// The 16-digit account number itself; there is no recovery if it is lost.
    Account,
    /// A per-machine key from pairing, revocable without touching the account.
    Device,
}

/// How crowbot's machine and script keys begin (its accounts/keys.py PREFIX).
pub const KEY_PREFIX: &str = "crow_";

impl KeyKind {
    /// What a typed key is: one starting `crow_` is a machine's or a script's, anything else an
    /// account number.
    pub fn of(secret: &str) -> Self {
        let head = secret.trim_start().get(..KEY_PREFIX.len()).unwrap_or("");
        if head.eq_ignore_ascii_case(KEY_PREFIX) {
            Self::Device
        } else {
            Self::Account
        }
    }
}

/// Words that differ by the kind of key this machine keeps: a data file's table of both.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ByKind {
    account: String,
    device: String,
}

impl ByKind {
    pub fn get(&self, kind: KeyKind) -> &str {
        match kind {
            KeyKind::Account => &self.account,
            KeyKind::Device => &self.device,
        }
    }
}

/// No `Debug`: it holds the secret.
pub struct Key {
    pub secret: String,
    pub origin: Origin,
}

#[derive(Debug)]
pub enum Origin {
    Env,
    File { kind: KeyKind, hint: String },
}

#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(default = "io::secret::version")]
    v: u32,
    kind: KeyKind,
    hint: String,
    created: Timestamp,
    scheme: String,
    secret: String,
}

/// The key this process uses: the environment's, else the stored one.
pub fn load(paths: &Paths) -> anyhow::Result<Option<Key>> {
    match from_env() {
        Some(key) => Ok(Some(key)),
        None => stored(paths),
    }
}

/// The variable a key in the environment comes from.
pub const ENV_VAR: &str = "CROWBOT_API_KEY";

/// Whether `CROWBOT_API_KEY` is set, and so used over any stored key.
pub fn env_shadows() -> bool {
    from_env().is_some()
}

/// `CROWBOT_API_KEY`, if set.
fn from_env() -> Option<Key> {
    io::env::var(ENV_VAR).map(|secret| Key {
        secret: normalize(&secret),
        origin: Origin::Env,
    })
}

/// The key saved on this machine, whatever the environment says.
pub fn stored(paths: &Paths) -> anyhow::Result<Option<Key>> {
    let path = paths.auth();
    let Some(text) = io::fs::read_string(&path)? else {
        return Ok(None);
    };
    // The reason first: the welcome card cuts a long line, and a home path can be long.
    let unreadable = || {
        format!(
            "The stored key is unreadable; `crowbot logout` removes {}",
            path.display()
        )
    };
    let stored: Stored = serde_json::from_str(&text).with_context(unreadable)?;
    let opened = io::secret::open_b64(&stored.scheme, &stored.secret).with_context(unreadable)?;
    let secret = String::from_utf8(opened).with_context(unreadable)?;
    Ok(Some(Key {
        secret,
        origin: Origin::File {
            kind: stored.kind,
            hint: stored.hint,
        },
    }))
}

/// What a new key would replace: the stored key's kind and hint, never its secret.
pub fn held(paths: &Paths) -> anyhow::Result<Option<(KeyKind, String)>> {
    Ok(stored(paths)?.and_then(|key| match key.origin {
        Origin::File { kind, hint } => Some((kind, hint)),
        Origin::Env => None,
    }))
}

pub fn save(paths: &Paths, secret: &str, kind: KeyKind) -> anyhow::Result<()> {
    let secret = normalize(secret);
    let (scheme, sealed) = io::secret::seal_b64(secret.as_bytes())?;
    let stored = Stored {
        v: io::secret::version(),
        kind,
        hint: hint(&secret),
        created: io::clock::now(),
        scheme: scheme.to_owned(),
        secret: sealed,
    };
    io::fs::write_atomic(
        &paths.auth(),
        &serde_json::to_vec_pretty(&stored)?,
        Access::Private,
    )?;
    Ok(())
}

/// Checks `secret` with crowbot, stores it, and switches this process to it.
pub async fn adopt(
    api: &Api,
    paths: &Paths,
    secret: &str,
    kind: KeyKind,
) -> anyhow::Result<LoggedIn> {
    let secret = normalize(secret);
    let me = account::me(&api.with_key(secret.clone()))
        .await
        .map_err(unknown_key)
        .context("checking that key with crowbot")?;
    // A newer account number signs in to the chat and nothing else: storing it would leave a
    // CLI that every request refuses.
    if me.key.as_ref().is_some_and(|key| !key.can("api")) {
        return Err(ApiError::from(ErrorInfo::local(
            "key_cannot",
            "that account number is not an API key; pair this machine with `crowbot login`",
        ))
        .into());
    }
    save(paths, &secret, kind)?;
    let hint = hint(&secret);
    api.set_key(Some(secret));
    Ok(LoggedIn { kind, hint, me })
}

/// A key refused while it is being checked was never accepted, so "it may have been revoked"
/// would mislead: it reads as a key crowbot does not know.
fn unknown_key(mut e: ApiError) -> ApiError {
    if e.info.kind == "invalid_api_key" {
        e.info.kind = "key_unknown".to_owned();
    }
    e
}

/// A login that went through: the kind of key, its hint, and the account it opens. The secret
/// stays in auth.
pub struct LoggedIn {
    pub kind: KeyKind,
    pub hint: String,
    pub me: Me,
}

/// A new account, saved here. No `Debug`: it holds the account number.
pub struct SignedUp {
    pub number: String,
    /// The number grouped for reading.
    pub formatted: String,
    /// What this machine stored: its own key, or the number from a crowbot that hands over none.
    pub kept: KeyKind,
}

/// Creates an account, stores this machine's key to it (its number, from a crowbot that hands
/// over no key) and switches this process to it. The number itself is only shown.
pub async fn sign_up(api: &Api, paths: &Paths) -> anyhow::Result<SignedUp> {
    let account = signup::register(api).await?;
    let (secret, kind) = match &account.api_key {
        Some(key) => (key, KeyKind::Device),
        None => (&account.account_number, KeyKind::Account),
    };
    // Nothing awaits between creating and saving, so dropping this future can never lose the
    // only copy of the key.
    save(paths, secret, kind)?;
    api.set_key(Some(normalize(secret)));
    Ok(SignedUp {
        number: account.account_number,
        formatted: account.formatted,
        kept: kind,
    })
}

/// This machine's own key, when crowbot still takes it, with this process switched to it: pairing
/// again would only mint another. `None` when there is none or it no longer works.
pub async fn paired(api: &Api, paths: &Paths) -> anyhow::Result<Option<LoggedIn>> {
    // One that cannot be read is replaced, as pairing always has.
    let Ok(Some(Key {
        secret,
        origin: Origin::File { kind, hint },
    })) = stored(paths)
    else {
        return Ok(None);
    };
    if kind != KeyKind::Device {
        return Ok(None);
    }
    match account::me(&api.with_key(secret.clone())).await {
        Ok(me) if me.may("api") => {
            api.set_key(Some(secret));
            Ok(Some(LoggedIn { kind, hint, me }))
        }
        Ok(_) => Ok(None),
        Err(e) if e.info.kind == "invalid_api_key" => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Pairs this machine once the user has the code `started` gives: opens the page, waits for the
/// approval, and keeps the device key.
// CEILING: each pairing mints a key and logout leaves it live (crowbot refuses to revoke the key
// that asks), so re-pairing one machine fills the account's 25 live keys. Upgrade: a crowbot
// route that revokes the asking key, called by logout.
pub async fn pair(api: &Api, paths: &Paths, started: &Started) -> anyhow::Result<LoggedIn> {
    io::proc::open_url(&pair::page());
    let key = pair::wait(api, started).await?;
    adopt(api, paths, &key, KeyKind::Device).await
}

/// Removes the stored key, and has `api` go on with the environment's key if there is one;
/// `false` when no key was stored.
pub fn forget(api: &Api, paths: &Paths) -> anyhow::Result<bool> {
    let removed = io::fs::remove(&paths.auth())?;
    api.set_key(from_env().map(|key| key.secret));
    Ok(removed)
}

/// How many trailing characters of a key are ever shown.
pub const HINT_CHARS: usize = 4;

/// The last few characters, enough to tell keys apart without revealing them.
pub fn hint(secret: &str) -> String {
    shorten::tail(secret, HINT_CHARS)
}

/// Account numbers are shown grouped with spaces; people paste them that way.
fn normalize(secret: &str) -> String {
    secret.split_whitespace().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_key_is_a_device_key_by_its_prefix_alone() {
        assert_eq!(
            KeyKind::of("crow_abcdefghijkmnpqrstuvwxyz23456789"),
            KeyKind::Device
        );
        assert_eq!(KeyKind::of(" CROW_abc"), KeyKind::Device);
        assert_eq!(KeyKind::of("4192 0837 5561 2094"), KeyKind::Account);
        assert_eq!(KeyKind::of("crow"), KeyKind::Account);
        assert_eq!(KeyKind::of(""), KeyKind::Account);
    }

    #[test]
    fn save_load_forget_round_trip() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().into(), home.path().into());
        save(&paths, "4192 0837 5561 2094", KeyKind::Account).unwrap();
        let text = io::fs::read_string(&paths.auth()).unwrap().unwrap();
        assert!(!text.contains("4192083755612094") || cfg!(not(windows)));
        // `stored`, not `load`: a developer's exported CROWBOT_API_KEY must not win here.
        let key = stored(&paths).unwrap().unwrap();
        assert_eq!(key.secret, "4192083755612094");
        assert!(
            matches!(key.origin, Origin::File { kind: KeyKind::Account, ref hint } if hint == "…2094")
        );
        let http = crate::io::http::Http::new(std::time::Duration::from_secs(1)).unwrap();
        let api = Api::new(http, Some(key.secret));
        assert!(forget(&api, &paths).unwrap());
        assert!(stored(&paths).unwrap().is_none());
        // What is left is whatever the environment holds.
        assert_eq!(api.has_key(), from_env().is_some());
    }

    #[tokio::test]
    async fn a_machines_key_is_kept_while_crowbot_takes_it() {
        use axum::http::{HeaderMap, StatusCode};
        let base = crate::testing::serve(|_| {
            let me = |headers: HeaderMap| async move {
                match headers["authorization"].to_str().unwrap() {
                    "Bearer crow_good" => (StatusCode::OK, "{}"),
                    "Bearer crow_down" => (StatusCode::BAD_GATEWAY, "{}"),
                    _ => (
                        StatusCode::UNAUTHORIZED,
                        r#"{"error": {"message": "no", "type": "invalid_api_key"}}"#,
                    ),
                }
            };
            axum::Router::new().route("/api/me", axum::routing::get(me))
        })
        .await;
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().into(), home.path().into());
        let http = crate::io::http::Http::new(std::time::Duration::from_secs(5)).unwrap();
        let api = Api::redirected(http, "another", &base);
        assert!(paired(&api, &paths).await.unwrap().is_none(), "none stored");
        save(&paths, "crow_revoked", KeyKind::Device).unwrap();
        assert!(paired(&api, &paths).await.unwrap().is_none());
        save(&paths, "4192083755612094", KeyKind::Account).unwrap();
        assert!(paired(&api, &paths).await.unwrap().is_none());
        // Whether it still works is not known, so no second key is made.
        save(&paths, "crow_down", KeyKind::Device).unwrap();
        assert!(paired(&api, &paths).await.is_err());
        save(&paths, "crow_good", KeyKind::Device).unwrap();
        let kept = paired(&api, &paths).await.unwrap().unwrap();
        assert_eq!((kept.kind, kept.hint.as_str()), (KeyKind::Device, "…good"));
        assert!(account::me(&api).await.is_ok(), "the process now uses it");
    }

    #[test]
    fn every_way_the_file_can_be_unreadable_names_it_and_the_fix() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().into(), home.path().into());
        save(&paths, "4192 0837 5561 2094", KeyKind::Account).unwrap();
        let good: serde_json::Value =
            serde_json::from_str(&io::fs::read_string(&paths.auth()).unwrap().unwrap()).unwrap();
        let mut bad_secret = good.clone();
        bad_secret["secret"] = "not base64!".into();
        let mut bad_scheme = good;
        bad_scheme["scheme"] = "rot13".into();
        for broken in [
            "{".to_owned(),
            bad_secret.to_string(),
            bad_scheme.to_string(),
        ] {
            io::fs::write_atomic(&paths.auth(), broken.as_bytes(), Access::Private).unwrap();
            let err = format!("{:#}", stored(&paths).err().expect("unreadable"));
            assert!(err.contains(&paths.auth().display().to_string()), "{err}");
            assert!(err.contains("crowbot logout"), "{err}");
        }
    }
}

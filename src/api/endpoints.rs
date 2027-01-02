use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use crate::data;
use crate::io;
use crate::io::http::Method;
use crate::text::template;

static CATALOG: LazyLock<Catalog> = data::load!("endpoints.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    origins: BTreeMap<String, Origin>,
    endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Origin {
    url: String,
    env: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub origin: String,
    pub method: Method,
    pub path: String,
    #[serde(default)]
    pub auth: Auth,
}

/// Whether a call carries the account key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    None,
    /// When there is one.
    Offered,
    /// Without one the call is not made.
    Required,
}

/// Endpoint ids are fixed strings in feature code, so an unknown one is a programming error.
pub fn get(id: &str) -> &'static Endpoint {
    CATALOG
        .endpoints
        .get(id)
        .unwrap_or_else(|| panic!("no endpoint `{id}` in data/endpoints.toml"))
}

pub fn origin(name: &str) -> String {
    let origin = &CATALOG.origins[name];
    io::env::var(&origin.env)
        .unwrap_or_else(|| origin.url.clone())
        .trim_end_matches('/')
        .to_owned()
}

pub fn url(endpoint: &Endpoint, args: &[(&str, &str)]) -> String {
    format!("{}{}", origin(&endpoint.origin), path(endpoint, args))
}

/// The endpoint's path with its `{placeholders}` filled.
pub fn path(endpoint: &Endpoint, args: &[(&str, &str)]) -> String {
    template::fill(&endpoint.path, args)
}

/// `text` with crowbot's addresses in it: `{api}`, `{chat}` and, where funds are added, `{topup}`.
pub fn named(text: &str) -> String {
    let page = |id| url(get(id), &[]);
    template::fill(
        text,
        &[
            ("api", &origin("api")),
            ("chat", &page("chat_page")),
            ("topup", &page("topup_page")),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_endpoint_names_a_known_origin() {
        for (id, endpoint) in &CATALOG.endpoints {
            assert!(
                CATALOG.origins.contains_key(&endpoint.origin),
                "endpoint {id} uses unknown origin {}",
                endpoint.origin
            );
        }
    }

    #[test]
    fn placeholders_are_filled() {
        let endpoint = Endpoint {
            origin: "api".into(),
            method: Method::Get,
            path: "/api/pair/{code}".into(),
            auth: Auth::None,
        };
        assert!(url(&endpoint, &[("code", "abc")]).ends_with("/api/pair/abc"));
    }
}

//! Pages as obscura draws them, from a server on this machine.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use serde_json::json;

use super::answers;
use crate::Sandbox;

/// Fetches `page`; what the model was told, and how often the page was asked for.
async fn read(page: &'static str) -> (String, usize) {
    let asked: Arc<AtomicUsize> = Arc::default();
    let count = asked.clone();
    let app = Router::new()
        .route(
            "/",
            get(move || async move {
                count.fetch_add(1, Ordering::Relaxed);
                Html(page)
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                "words that came late"
            }),
        )
        .route("/tick", get(|| async { "tick" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let said = answers(&Sandbox::default(), [("webfetch", json!({"url": url}))]).await;
    (said.concat(), asked.load(Ordering::Relaxed))
}

#[tokio::test]
#[ignore = "needs obscura; run with `make live`"]
async fn a_page_without_scripts_starts_no_browser() {
    let (said, asked) = read("<h1>Plain</h1><p>words</p>").await;
    assert!(said.contains("words"), "{said}");
    assert_eq!(asked, 1, "{said}");
}

#[tokio::test]
#[ignore = "needs obscura; run with `make live`"]
async fn a_page_is_drawn_with_the_data_its_script_asked_for() {
    let page = "<p id=a>loading</p><script>fetch('/slow').then(r => r.text())\
        .then(t => { document.getElementById('a').textContent = t })</script>";
    let (said, _) = read(page).await;
    assert!(said.contains("words that came late"), "{said}");
}

#[tokio::test]
#[ignore = "needs obscura; run with `make live`"]
async fn a_page_that_never_goes_quiet_is_drawn_as_it_stands() {
    let page = "<p id=a>loading</p><script>document.getElementById('a').textContent = 'drawn';\
        setInterval(() => fetch('/tick'), 200)</script>";
    let (said, _) = read(page).await;
    assert!(said.contains("drawn"), "{said}");
}

#[tokio::test]
#[ignore = "needs obscura; run with `make live`"]
async fn a_script_that_hangs_leaves_what_was_fetched() {
    let (said, _) = read("<p>first words</p><script>while (true) {}</script>").await;
    assert!(said.contains("first words"), "{said}");
    assert!(said.contains("obscura could not draw it"), "{said}");
}

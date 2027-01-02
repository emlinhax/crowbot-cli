//! A page as a browser draws it: obscura, a headless one the user may have installed, runs its
//! scripts and gives the result as Markdown.
// CEILING: where the page's scripts or a later redirect lead it is not asked about, as it is for a
// page that is only fetched. Upgrade: have obscura report each host, and ask before it goes on.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use url::{Host, Url};

use super::{Page, TEXT};
use crate::config::limits;
use crate::io::proc::{self, Program};

pub fn find() -> Option<PathBuf> {
    proc::which("obscura")
}

/// A page is drawn once it asks the network for nothing more, as its text often comes that way. One
/// that never stops asking is drawn as it stands.
pub async fn read(program: &Path, cwd: &Path, url: &Url) -> Result<Page, String> {
    let limits = limits::get();
    let quiet = limits.webfetch.quiet_secs.value;
    match draw(program, cwd, url, "networkidle0", quiet).await {
        Ok(page) => Ok(page),
        Err(_) => {
            let loaded = limits.http.fetch_timeout_secs.value;
            draw(program, cwd, url, "load", loaded).await
        }
    }
}

/// The page as obscura has it when `until` comes, which may take `secs`.
async fn draw(
    program: &Path,
    cwd: &Path,
    url: &Url,
    until: &str,
    secs: u64,
) -> Result<Page, String> {
    let secs = secs.to_string();
    let mut args = [
        "fetch",
        url.as_str(),
        "--dump",
        "markdown",
        "--quiet",
        "--wait-until",
        until,
        "--timeout",
        &secs,
    ]
    .map(str::to_owned)
    .to_vec();
    // A page on the web has no business with this machine or its network.
    if is_local(url) {
        args.push("--allow-private-network".to_owned());
    }
    let drawn = proc::exec(&Program {
        program,
        args: &args,
        cwd,
        env: &[],
        unset: &[],
        timeout: Duration::from_secs(limits::get().webfetch.draw_secs.value),
    })
    .await
    .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&drawn.stdout).into_owned();
    if !drawn.ok() || text.trim().is_empty() {
        let why = String::from_utf8_lossy(&drawn.stderr);
        let why = why.lines().rfind(|line| !line.trim().is_empty());
        return Err(why.unwrap_or(&TEXT.silent).trim().to_owned());
    }
    Ok(Page {
        text,
        details: Some(json!({"url": url.as_str(), "drawn_by": "obscura"})),
        ..Page::default()
    })
}

/// Whether the host asked for is itself this machine or an address on its network. A name that only
/// resolves to one is not: obscura refuses it, and the page stays as it was fetched.
fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_host_that_is_itself_local_is_one() {
        let local = |url: &str| is_local(&Url::parse(url).unwrap());
        for url in [
            "http://localhost:3000/",
            "http://app.localhost/",
            "http://127.0.0.1/",
            "http://192.168.1.4:8080/x",
            "http://[::1]:5173/",
            "http://[fd00::1]/",
        ] {
            assert!(local(url), "{url}");
        }
        for url in [
            "https://docs.rs/",
            "https://localhost.example.com/",
            "https://example.com/?next=http://127.0.0.1/",
            "http://1.1.1.1/",
            "http://172.32.0.1/",
        ] {
            assert!(!local(url), "{url}");
        }
    }

    /// A stand-in for obscura: `sh`, which takes the first argument, `fetch`, for its script.
    #[cfg(unix)]
    async fn drawn(script: &str, url: &str) -> Result<Page, String> {
        use crate::io::fs;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fetch");
        fs::write_atomic(&file, script.as_bytes(), fs::Access::Shared).unwrap();
        let sh = proc::which("sh").unwrap();
        read(&sh, dir.path(), &Url::parse(url).unwrap()).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_drawn_page_is_what_it_printed_and_a_failure_its_last_words() {
        let page = drawn("echo \"$@\"", "https://example.com/a").await.unwrap();
        assert_eq!(
            page.text.trim(),
            "https://example.com/a --dump markdown --quiet --wait-until networkidle0 --timeout 15"
        );
        let restless = "case \"$*\" in *networkidle0*) exit 1;; esac; echo \"$@\"";
        let page = drawn(restless, "https://example.com/a").await.unwrap();
        assert_eq!(
            page.text.trim(),
            "https://example.com/a --dump markdown --quiet --wait-until load --timeout 30"
        );
        let page = drawn("echo \"$@\"", "http://localhost:1/").await.unwrap();
        assert!(
            page.text.contains("--allow-private-network"),
            "{}",
            page.text
        );
        let url = "https://example.com/";
        let why = drawn("echo loading >&2; echo no route >&2; exit 1", url).await;
        assert_eq!(why.err().unwrap(), "no route");
        assert_eq!(
            drawn("true", url).await.err().unwrap(),
            "it printed nothing"
        );
    }
}

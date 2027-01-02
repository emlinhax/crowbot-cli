//! Why a server failed: on one line for whoever reads it, with all it printed beside that. A
//! program that fails prints a screen of traceback around the one line that matters.

use crate::config::limits;
use crate::mcp::protocol::DATA;
use crate::text::controls::for_terminal;
use crate::text::shorten;
use crate::text::template::fill;
use crate::text::wildcard::wildcard;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Why {
    pub line: String,
    /// All it printed, when `line` holds only a part of it.
    pub printed: Option<String>,
}

impl From<String> for Why {
    fn from(line: String) -> Self {
        Self {
            line,
            printed: None,
        }
    }
}

impl Why {
    /// `why`, and what the server printed on the way, if anything.
    pub fn printing(why: &str, printed: &str) -> Self {
        let Some(gist) = gist(printed) else {
            return why.to_owned().into();
        };
        let line = shorten::line(&gist, limits::get().mcp.gist_chars.value);
        Self {
            printed: (line != printed.trim()).then(|| printed.trim().to_owned()),
            line: fill(&DATA.text.said, &[("why", why), ("line", &line)]),
        }
    }
}

/// The line of `printed` that says what went wrong: the last to read like an error, as `[gist]`
/// has them, else the last with a word in it.
fn gist(printed: &str) -> Option<String> {
    let lines: Vec<String> = printed
        .lines()
        // Python draws a group of errors behind rails.
        .map(|line| for_terminal(line).trim_matches([' ', '|']).to_owned())
        .filter(|line| line.chars().any(char::is_alphabetic))
        .collect();
    let like = |patterns: &[String], line: &str| patterns.iter().any(|p| wildcard(p, line));
    let said = || lines.iter().rev().filter(|l| !like(&DATA.gist.aside, l));
    DATA.gist
        .errors
        .iter()
        .find_map(|pattern| said().find(|line| wildcard(pattern, line)))
        .or_else(|| said().next())
        .or(lines.last())
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(printed: &str) -> String {
        gist(printed).unwrap()
    }

    #[test]
    fn a_traceback_is_told_by_its_exception() {
        let plain = "INFO starting\nTraceback (most recent call last):\n  File \"server.py\", line 9, in <module>\n    raise RuntimeError(\"Error: no\")\nConnectionRefusedError: [Errno 111] Connection refused\n";
        assert_eq!(
            line(plain),
            "ConnectionRefusedError: [Errno 111] Connection refused"
        );
        let group = "  + Exception Group Traceback (most recent call last):\n  |   File \"a.py\", line 1\n  | ExceptionGroup: unhandled errors in a TaskGroup (1 sub-exception)\n  +-+---------------- 1 ----------------\n    | Traceback (most recent call last):\n    | httpx.ConnectError: All connection attempts failed\n    +------------------------------------\n";
        assert_eq!(
            line(group),
            "httpx.ConnectError: All connection attempts failed"
        );
        let advice = "httpx.HTTPStatusError: Client error '401 Unauthorized'\nFor more information check: https://example.com/401\n";
        assert_eq!(
            line(advice),
            "httpx.HTTPStatusError: Client error '401 Unauthorized'"
        );
    }

    #[test]
    fn node_and_npm_are_told_by_their_error_and_not_their_last_line() {
        let node = "node:internal/modules/cjs/loader:1225\n  throw err;\n  ^\n\nError: Cannot find module '/srv/index.js'\n    at Module._resolveFilename (node:internal/modules/cjs/loader:1222:15) {\n  code: 'MODULE_NOT_FOUND',\n}\n\nNode.js v20.20.2\n";
        assert_eq!(line(node), "Error: Cannot find module '/srv/index.js'");
        let npm = "npm error code E404\nnpm error 404 Not Found - GET https://registry.npmjs.org/no-mcp - Not found\nnpm error 404\nnpm error 404  'no-mcp@*' is not in this registry.\nnpm error 404 also install from a tarball, folder, http url, or git folder.\nnpm error A complete log of this run can be found in: /home/u/.npm/_logs/x.log\n";
        assert_eq!(
            line(npm),
            "npm error 404 Not Found - GET https://registry.npmjs.org/no-mcp - Not found"
        );
    }

    #[test]
    fn without_an_error_the_last_words_are_told() {
        assert_eq!(
            line("loading\nset API_KEY first\n\n----\n"),
            "set API_KEY first"
        );
        assert_eq!(gist("\n ---- \n"), None);
        assert_eq!(gist(""), None);
    }

    #[test]
    fn what_is_printed_is_kept_beside_the_line_only_when_it_is_more() {
        let short = Why::printing("it exited", "no key\n");
        assert_eq!(short.printed, None);
        assert!(short.line.contains("it exited") && short.line.contains("no key"));
        let long = Why::printing("it exited", "one\ntwo\n");
        assert_eq!(long.printed.as_deref(), Some("one\ntwo"));
        assert!(!long.line.contains("one"));
        let cut = "x".repeat(limits::get().mcp.gist_chars.value + 1);
        assert_eq!(Why::printing("it exited", &cut).printed, Some(cut));
        assert_eq!(
            Why::printing("it exited", ""),
            "it exited".to_owned().into()
        );
    }
}

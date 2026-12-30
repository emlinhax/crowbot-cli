//! Session-scoped stdio language servers. Documents are open only for a single query.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Result, bail, ensure};
use futures_util::stream::{self, BoxStream, StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use url::Url;

mod pool;

pub(crate) use pool::Pool;

use crate::config::limits;
use crate::data;

static TEXT: LazyLock<Text> = data::load!("tools/lsp.toml", "protocol");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    header: String,
    closed: String,
    size: String,
    invalid: String,
    unknown_method: String,
    encoding: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Server {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub languages: BTreeMap<String, String>,
    #[serde(default)]
    options: Value,
    #[serde(default)]
    wait_for_quiescence: bool,
}

pub(crate) struct Query<'a> {
    pub server: &'a Server,
    pub language: &'a str,
    pub root: &'a Path,
    pub uri: Url,
    pub text: String,
    pub method: &'static str,
    pub params: Value,
}

/// Reject devices and bound the read itself, not just the size reported before opening.
pub(crate) fn source(path: &Path, max: usize) -> io::Result<Option<String>> {
    let metadata = path.metadata()?;
    if !metadata.is_file() || metadata.len() > max as u64 {
        return Ok(None);
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(max as u64 + 1)
        .read_to_string(&mut text)?;
    Ok((text.len() <= max && !text.contains('\0')).then_some(text))
}

struct Client<W> {
    reader: BoxStream<'static, Result<Value>>,
    writer: W,
    id: i32,
    version: i32,
    diagnostic_provider: Value,
}

#[derive(Debug, thiserror::Error)]
#[error("{}", TEXT.invalid)]
struct AmbiguousDiagnostics;

impl<W: AsyncWrite + Unpin> Client<W> {
    fn new(reader: impl AsyncBufRead + Unpin + Send + 'static, writer: W) -> Self {
        // Keep partial frames in the stream when waking an idle reader mid-header or mid-body.
        let reader = stream::try_unfold(reader, |mut input| async move {
            let msg = receive(&mut input).await?;
            Ok(Some((msg, input)))
        });
        Self {
            reader: reader.boxed(),
            writer,
            id: 0,
            version: 0,
            diagnostic_provider: Value::Null,
        }
    }

    async fn initialize(&mut self, query: &Query<'_>) -> Result<()> {
        let root =
            Url::from_file_path(query.root).map_err(|_| anyhow::anyhow!("{}", TEXT.invalid))?;
        let name = query.root.file_name().unwrap_or_default().to_string_lossy();
        let init = json!({
            "processId": std::process::id(), "rootUri": root.as_str(),
            "workspaceFolders": [{"uri":root.as_str(), "name":name}],
            "initializationOptions":query.server.options,
            "capabilities": {
                "general":{"positionEncodings":["utf-16"]},
                "workspace":{"workspaceEdit":{"documentChanges":true}},
                "textDocument":{
                    "diagnostic":{},"publishDiagnostics":{"versionSupport":true},"callHierarchy":{},"rename":{},
                    "codeAction":{"codeActionLiteralSupport":{"codeActionKind":{"valueSet":[""]}}}
                },
                "experimental":{"serverStatusNotification":query.server.wait_for_quiescence}
            }
        });
        let result = self.request("initialize", init).await?;
        let caps = &result["capabilities"];
        ensure!(caps.is_object(), "{}", TEXT.invalid);
        ensure!(
            caps["positionEncoding"]
                .as_str()
                .is_none_or(|s| s == "utf-16"),
            "{}",
            TEXT.encoding
        );
        self.diagnostic_provider = caps["diagnosticProvider"].clone();
        self.notify("initialized", json!({})).await?;
        // Some servers identify themselves but only advertise the status extension client-side.
        if query.server.wait_for_quiescence
            && (caps["experimental"]["serverStatusNotification"] == true
                || result["serverInfo"]["name"].as_str() == Some(query.server.program.as_str()))
        {
            loop {
                let msg = self.next().await?;
                if msg["method"] == "experimental/serverStatus"
                    && msg["params"]["quiescent"] == true
                {
                    break;
                }
            }
        }
        Ok(())
    }

    async fn execute(&mut self, query: &Query<'_>) -> Result<Value> {
        if self.version == 0 {
            self.initialize(query).await?;
        }
        self.version = self
            .version
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("{}", TEXT.invalid))?;
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{
                "uri":query.uri.as_str(), "version":self.version, "languageId":query.language, "text":query.text
            }}),
        )
        .await?;
        match query.method {
            "callHierarchy/incomingCalls" | "callHierarchy/outgoingCalls" => {
                let prepared = self
                    .request("textDocument/prepareCallHierarchy", query.params.clone())
                    .await?;
                if prepared.is_null() || prepared.as_array().is_some_and(Vec::is_empty) {
                    return Ok(Value::Null);
                }
                // One symbol and one hop: never fan out across overloads or recurse.
                let item = &prepared[0];
                ensure!(valid_item(query.root, item), "{}", TEXT.invalid);
                return self.request(query.method, json!({"item":item})).await;
            }
            "textDocument/diagnostic" => {}
            _ => return self.request(query.method, query.params.clone()).await,
        }
        if self.diagnostic_provider.is_object() || self.diagnostic_provider == true {
            let mut params = query.params.clone();
            if let Some(id) = self.diagnostic_provider["identifier"].as_str() {
                params["identifier"] = json!(id);
            }
            let mut report = self.request(query.method, params).await?;
            ensure!(report["items"].is_array(), "{}", TEXT.invalid);
            return Ok(report["items"].take());
        }
        // Only pushes for this document during this wait establish version support.
        let mut versioned_push = false;
        loop {
            let mut msg = self.next().await?;
            let params = &msg["params"];
            if msg["method"] == "textDocument/publishDiagnostics"
                && params["uri"]
                    .as_str()
                    .is_some_and(|s| same_uri(&query.uri, s))
            {
                if params["version"].is_null() && !versioned_push {
                    // On reuse a close notification or delayed result can have the same URI.
                    ensure!(self.version == 1, AmbiguousDiagnostics);
                } else if params["version"] != self.version {
                    versioned_push |= params["version"].is_i64();
                    continue;
                }
                ensure!(params["diagnostics"].is_array(), "{}", TEXT.invalid);
                return Ok(msg["params"]["diagnostics"].take());
            }
        }
    }

    async fn close(&mut self, uri: &Url) -> Result<()> {
        self.notify(
            "textDocument/didClose",
            json!({"textDocument":{"uri":uri.as_str()}}),
        )
        .await
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        send(
            &mut self.writer,
            json!({"jsonrpc":"2.0", "method":method, "params":params}),
        )
        .await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id = self
            .id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("{}", TEXT.invalid))?;
        let id = self.id;
        send(
            &mut self.writer,
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}),
        )
        .await?;
        loop {
            let mut msg = self.next().await?;
            if msg["id"] != id {
                continue;
            }
            if let Some(message) = msg["error"]["message"].as_str() {
                bail!(
                    "{method}: {}",
                    crate::text::shorten::line(message, limits::get().tools.max_line_chars.value)
                );
            }
            ensure!(msg.get("result").is_some(), "{}", TEXT.invalid);
            return Ok(msg["result"].take());
        }
    }

    async fn next(&mut self) -> Result<Value> {
        loop {
            let msg = self.reader.try_next().await?.ok_or_else(closed)?;
            if !self.answer(&msg).await? {
                return Ok(msg);
            }
        }
    }

    /// Server request ids can coincide with ours. Never dispatch a command, edit or URL.
    async fn answer(&mut self, msg: &Value) -> Result<bool> {
        ensure!(msg["jsonrpc"] == "2.0", "{}", TEXT.invalid);
        let (Some(method), Some(id)) = (msg["method"].as_str(), msg.get("id")) else {
            return Ok(false);
        };
        let reply = match method {
            "workspace/configuration" => {
                let count = msg["params"]["items"].as_array().map_or(0, Vec::len);
                ensure!(
                    count <= limits::get().tools.max_lines.value,
                    "{}",
                    TEXT.size
                );
                json!({"jsonrpc":"2.0", "id":id, "result":vec![Value::Null; count]})
            }
            "window/showMessageRequest" | "window/workDoneProgress/create" => {
                json!({"jsonrpc":"2.0", "id":id, "result":null})
            }
            _ => {
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":TEXT.unknown_method}})
            }
        };
        send(&mut self.writer, reply).await?;
        Ok(true)
    }
}

/// Reject remote and non-project URIs before filesystem lookups, then check links too.
pub(crate) fn project_path(root: &Path, uri: &str) -> Option<PathBuf> {
    let url = Url::parse(uri).ok()?;
    if uri.len() > limits::get().tools.max_bytes.value
        || url.scheme() != "file"
        || url.host().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    if !relative.components().all(|part| {
        matches!(part, Component::Normal(name) if !name.to_string_lossy().contains([':', '\\', '\0']))
    }) {
        return None;
    }
    let real = std::fs::canonicalize(&path).ok()?;
    let base = std::fs::canonicalize(root).ok()?;
    (real.starts_with(base) && real.is_file()).then_some(path)
}

type Position = (u32, u32);

pub(crate) fn range(value: &Value) -> Option<(Position, Position)> {
    let position = |p: &Value| {
        let line = i32::try_from(p["line"].as_u64()?).ok()?;
        let character = i32::try_from(p["character"].as_u64()?).ok()?;
        Some((line as u32, character as u32))
    };
    let start = position(&value["start"])?;
    let end = position(&value["end"])?;
    (start <= end).then_some((start, end))
}

fn valid_item(root: &Path, item: &Value) -> bool {
    let (Some((start, end)), Some((a, b))) =
        (range(&item["range"]), range(&item["selectionRange"]))
    else {
        return false;
    };
    start <= a
        && b <= end
        && item["name"].as_str().is_some_and(|s| !s.is_empty())
        && matches!(item["kind"].as_u64(), Some(1..=26))
        && item["uri"]
            .as_str()
            .and_then(|uri| project_path(root, uri))
            .is_some()
}

fn same_uri(uri: &Url, other: &str) -> bool {
    uri.as_str() == other
        || Url::parse(other).is_ok_and(|url| {
            url.scheme() == "file"
                && url
                    .to_file_path()
                    .is_ok_and(|path| uri.to_file_path().is_ok_and(|ours| path == ours))
        })
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), msg: Value) -> Result<()> {
    let body = serde_json::to_vec(&msg)?;
    ensure!(
        body.len() <= limits::get().tools.lsp_message_bytes.value,
        "{}",
        TEXT.size
    );
    writer
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, TEXT.closed.clone())
}

async fn receive(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut headers = (&mut *reader).take(limits::get().tools.max_bytes.value as u64);
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        let read = headers.read_line(&mut line).await?;
        ensure!(read != 0, closed());
        if line == "\r\n" {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            bail!("{}", TEXT.header)
        };
        if key.eq_ignore_ascii_case("content-length") {
            ensure!(length.is_none(), "{}", TEXT.header);
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let Some(length) = length else {
        bail!("{}", TEXT.header)
    };
    ensure!(
        length <= limits::get().tools.lsp_message_bytes.value,
        "{}",
        TEXT.size
    );
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_is_bounded_utf8_not_a_device_or_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source.rs");
        std::fs::write(&file, "é").unwrap();
        assert_eq!(source(&file, 2).unwrap().as_deref(), Some("é"));
        assert!(source(&file, 1).unwrap().is_none());
        assert!(source(dir.path(), 10).unwrap().is_none());
        std::fs::write(&file, b"a\0b").unwrap();
        assert!(source(&file, 10).unwrap().is_none());
    }

    #[tokio::test]
    async fn frames_are_byte_counted_bounded_and_unambiguous() {
        let mut stream = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: 4\r\n\r\n\"\xc3\xa9\"".to_vec();
        send(&mut stream, json!("😀")).await.unwrap();
        let mut input = stream.as_slice();
        assert_eq!(receive(&mut input).await.unwrap(), "é");
        assert_eq!(receive(&mut input).await.unwrap(), "😀");
        assert!(input.is_empty());
        for frame in [
            "\r\n{}".to_owned(),
            "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}".to_owned(),
            "Content-Length: 3\r\n\r\n{}".to_owned(),
            "Content-Length: 2\r\n\r\n??".to_owned(),
            "X".repeat(limits::get().tools.max_bytes.value + 1),
        ] {
            assert!(receive(&mut frame.as_bytes()).await.is_err());
        }
        let too_big = format!(
            "Content-Length: {}\r\n\r\n",
            limits::get().tools.lsp_message_bytes.value + 1
        );
        assert_eq!(
            receive(&mut too_big.as_bytes())
                .await
                .unwrap_err()
                .to_string(),
            TEXT.size
        );
    }

    #[tokio::test]
    async fn fake_server_interleaves_requests_and_cannot_apply_edits() {
        let root = tempfile::tempdir().unwrap();
        let server: Server = serde_json::from_value(
            json!({"program":"fake","languages":{}, "wait_for_quiescence":true}),
        )
        .unwrap();
        let uri = Url::from_file_path(root.path().join("a #é.py")).unwrap();
        let mut query = Query {
            root: root.path(),
            server: &server,
            uri: uri.clone(),
            text: "é = 123".to_owned(),
            language: "python",
            method: "textDocument/hover",
            params: json!({"textDocument":{"uri":uri.as_str()},"position":{"line":0,"character":0}}),
        };
        let mut stream = Vec::new();
        for msg in [
            json!({"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"fake"},"capabilities":{}}}),
            json!({"jsonrpc":"2.0","method":"experimental/serverStatus","params":{"quiescent":true}}),
            json!({"jsonrpc":"2.0","method":"workspace/configuration","id":"a","params":{"items":[{},{}]}}),
            json!({"jsonrpc":"2.0","method":"workspace/applyEdit","id":2,"params":{}}),
            json!({"jsonrpc":"2.0","method":"window/logMessage"}),
            json!({"jsonrpc":"2.0","id":99,"result":null}),
            json!({"jsonrpc":"2.0","id":2,"result":{"contents":"int"}}),
            json!({"jsonrpc":"2.0","id":2,"result":{"contents":"stale"}}),
            json!({"jsonrpc":"2.0","id":3,"result":{"contents":"str"}}),
        ] {
            send(&mut stream, msg).await.unwrap();
        }
        let mut client = Client::new(std::io::Cursor::new(stream), Vec::new());
        assert_eq!(client.execute(&query).await.unwrap()["contents"], "int");
        client.close(&uri).await.unwrap();
        query.text = "é = 'text'".to_owned();
        assert_eq!(client.execute(&query).await.unwrap()["contents"], "str");
        client.close(&uri).await.unwrap();
        let mut sent = client.writer.as_slice();
        assert_eq!(receive(&mut sent).await.unwrap()["method"], "initialize");
        assert_eq!(receive(&mut sent).await.unwrap()["method"], "initialized");
        let open = receive(&mut sent).await.unwrap();
        assert_eq!(open["method"], "textDocument/didOpen");
        assert_eq!(open["params"]["textDocument"]["uri"], uri.as_str());
        assert_eq!(open["params"]["textDocument"]["text"], "é = 123");
        assert_eq!(open["params"]["textDocument"]["version"], 1);
        assert_eq!(receive(&mut sent).await.unwrap()["params"], query.params);
        assert_eq!(
            receive(&mut sent).await.unwrap()["result"],
            json!([null, null])
        );
        assert_eq!(receive(&mut sent).await.unwrap()["error"]["code"], -32601);
        let close = receive(&mut sent).await.unwrap();
        assert_eq!(close["method"], "textDocument/didClose");
        assert_eq!(close["params"]["textDocument"]["uri"], uri.as_str());
        let reopen = receive(&mut sent).await.unwrap();
        assert_eq!(reopen["method"], "textDocument/didOpen");
        assert_eq!(reopen["params"]["textDocument"]["text"], query.text);
        assert_eq!(reopen["params"]["textDocument"]["version"], 2);
        assert_eq!(receive(&mut sent).await.unwrap()["id"], 3);
        assert_eq!(receive(&mut sent).await.unwrap(), close);
        assert!(sent.is_empty());
    }

    #[tokio::test]
    async fn hierarchy_prepares_one_valid_project_item_before_requesting_calls() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("a.go");
        std::fs::write(&path, "f").unwrap();
        let uri = Url::from_file_path(path).unwrap();
        let server = serde_json::from_value(json!({"program":"fake","languages":{}})).unwrap();
        let position = json!({"line":0,"character":0});
        let range = json!({"start":position,"end":{"line":0,"character":1}});
        let item = json!({"uri":uri.as_str(),"name":"f","kind":12,"range":range,
            "selectionRange":range,"data":{"opaque":1}});
        let mut remote = item.clone();
        remote["uri"] = json!("https://example.org/a.go");
        let mut malformed = item.clone();
        malformed["selectionRange"]["end"]["line"] = json!(1);
        for (method, prepared) in [
            ("callHierarchy/incomingCalls", json!([item, item])),
            ("callHierarchy/outgoingCalls", json!([item])),
            ("callHierarchy/incomingCalls", json!([])),
            ("callHierarchy/incomingCalls", json!([remote])),
            ("callHierarchy/outgoingCalls", json!([malformed])),
        ] {
            let query = Query {
                root: root.path(),
                server: &server,
                uri: uri.clone(),
                text: "f".to_owned(),
                language: "go",
                method,
                params: json!({"textDocument":{"uri":uri.as_str()},"position":position}),
            };
            let result = json!([{"from":item,"to":item}]);
            let mut stream = Vec::new();
            for msg in [
                json!({"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}),
                json!({"jsonrpc":"2.0","id":2,"result":prepared}),
                json!({"jsonrpc":"2.0","id":3,"result":result}),
            ] {
                send(&mut stream, msg).await.unwrap();
            }
            let mut client = Client::new(std::io::Cursor::new(stream), Vec::new());
            let reply = client.execute(&query).await;
            let mut sent = client.writer.as_slice();
            for expected in ["initialize", "initialized", "textDocument/didOpen"] {
                assert_eq!(receive(&mut sent).await.unwrap()["method"], expected);
            }
            let prepare = receive(&mut sent).await.unwrap();
            assert_eq!(prepare["method"], "textDocument/prepareCallHierarchy");
            assert_eq!(prepare["params"], query.params);
            if prepared[0] == item {
                assert_eq!(reply.unwrap(), result);
                let request = receive(&mut sent).await.unwrap();
                assert_eq!(request["method"], method);
                assert_eq!(request["params"], json!({"item":item}));
            } else if prepared == json!([]) {
                assert!(reply.unwrap().is_null());
            } else {
                assert!(reply.is_err());
            }
            assert!(sent.is_empty());
        }
    }

    #[tokio::test]
    async fn pool_reuses_live_servers_and_discards_rejected_or_cancelled_exchanges() {
        // Return the request id to distinguish a warm exchange from a new process even
        // when the OS reuses the same pid. Count bytes, not UTF-16 characters, on Windows.
        #[cfg(windows)]
        let script = r#"
            $ErrorActionPreference = 'Stop'
            $inputStream = [Console]::OpenStandardInput()
            $outputStream = [Console]::OpenStandardOutput()
            while ($true) {
                $header = ''
                while (!$header.EndsWith("`r`n`r`n")) {
                    $byte = $inputStream.ReadByte()
                    if ($byte -lt 0) { exit 0 }
                    $header += [char]$byte
                }
                $size = [int]($header.Split(':')[1].Trim())
                $body = New-Object byte[] $size
                $n = 0
                while ($n -lt $size) {
                    $read = $inputStream.Read($body, $n, $size-$n)
                    if (!$read) { exit 1 }
                    $n += $read
                }
                $msg = [Text.Encoding]::UTF8.GetString($body) | ConvertFrom-Json
                if (!$msg.id -or $msg.method -eq 'hang') { continue }
                $reply = @{jsonrpc='2.0'; id=$msg.id}
                switch ($msg.method) {
                    'initialize' { $reply.result = @{capabilities=@{}} }
                    'restart' { if ($msg.id -ne 2) { exit 1 }; $reply.result = 'restarted' }
                    'fail' { $reply.error = @{code=-32601;message='failed'} }
                    'hover' { $reply.result = $msg.id }
                }
                $json = $reply | ConvertTo-Json -Depth 5 -Compress
                $frame = [Text.Encoding]::ASCII.GetBytes("Content-Length: $($json.Length)`r`n`r`n$json")
                $outputStream.Write($frame, 0, $frame.Length)
                $outputStream.Flush()
            }
        "#;
        #[cfg(unix)]
        let script = r#"
            while IFS= read -r header && IFS= read -r blank; do
                size=${header#Content-Length: }
                body=$(dd bs=1 count="${size%?}" 2>/dev/null) || exit 1
                case $body in
                    *'"method":"initialize"'*)
                        id=1
                        reply='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}' ;;
                    *'"method":"hang"'*) continue ;;
                    *'"method":"fail"'*)
                        id=$((id+1))
                        reply='{"jsonrpc":"2.0","id":'$id',"error":{"code":-32601,"message":"failed"}}' ;;
                    *'"method":"restart"'*)
                        [ "$id" = 1 ] || exit 1
                        id=2
                        reply='{"jsonrpc":"2.0","id":2,"result":"restarted"}' ;;
                    *'"method":"hover"'*)
                        id=$((id+1))
                        reply='{"jsonrpc":"2.0","id":'$id',"result":'$id'}' ;;
                    *) continue ;;
                esac
                printf 'Content-Length: %s\r\n\r\n%s' "${#reply}" "$reply"
            done
        "#;
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let (program, args) = (PathBuf::from("/bin/sh"), vec!["-c", script]);
        #[cfg(windows)]
        let (program, args) = (
            crate::io::proc::which("powershell.exe").unwrap(),
            vec!["-NoProfile", "-NonInteractive", "-Command", script],
        );
        let program = program.as_path();
        let server =
            serde_json::from_value(json!({"program":"fake","args":args,"languages":{}})).unwrap();
        let pool = Pool::default();
        let run = |method| {
            pool.run(
                program,
                Query {
                    root: root.path(),
                    server: &server,
                    uri: Url::from_file_path(root.path().join("a.go")).unwrap(),
                    text: String::new(),
                    language: "go",
                    method,
                    params: json!({}),
                },
            )
        };
        crate::io::clock::timeout(limits::get().tools.lsp_timeout_secs.secs(), async {
            let (a, b) = tokio::join!(run("hover"), run("hover"));
            let mut ids = [a.unwrap().as_u64().unwrap(), b.unwrap().as_u64().unwrap()];
            ids.sort();
            assert_eq!(ids, [2, 3]);
            assert_eq!(run("restart").await.unwrap(), "restarted");
            assert!(
                run("fail")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("failed")
            );
            assert_eq!(run("hover").await.unwrap(), 2);
            assert!(
                crate::io::clock::timeout(std::time::Duration::from_millis(100), run("hang"))
                    .await
                    .is_err()
            );
            assert_eq!(run("hover").await.unwrap(), 2);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn versioned_pushes_for_other_files_do_not_mask_ambiguous_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let uri = Url::from_file_path(root.path().join("main.go")).unwrap();
        let other = Url::from_file_path(root.path().join("other.go")).unwrap();
        let server = serde_json::from_value(json!({"program":"fake","languages":{}})).unwrap();
        let query = Query {
            root: root.path(),
            server: &server,
            uri: uri.clone(),
            text: String::new(),
            language: "go",
            method: "textDocument/diagnostic",
            params: json!({"textDocument":{"uri":uri.as_str()}}),
        };
        let mut stream = Vec::new();
        send(
            &mut stream,
            json!({"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}),
        )
        .await
        .unwrap();
        for params in [
            json!({"uri":uri.as_str(),"diagnostics":[]}),
            json!({"uri":other.as_str(),"version":2,"diagnostics":[]}),
            json!({"uri":uri.as_str(),"diagnostics":[{"message":"possibly stale"}]}),
        ] {
            send(
                &mut stream,
                json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":params}),
            )
            .await
            .unwrap();
        }
        let mut client = Client::new(std::io::Cursor::new(stream), Vec::new());
        assert_eq!(client.execute(&query).await.unwrap(), json!([]));
        client.close(&uri).await.unwrap();
        let error = client.execute(&query).await.unwrap_err();
        assert!(error.is::<AmbiguousDiagnostics>(), "{error}");
    }

    #[tokio::test]
    async fn diagnostics_pull_or_wait_for_the_open_document() {
        let root = tempfile::tempdir().unwrap();
        let uri = Url::from_file_path(root.path().join("main.go")).unwrap();
        let server = serde_json::from_value(json!({"program":"fake","languages":{}})).unwrap();
        let query = Query {
            root: root.path(),
            server: &server,
            uri: uri.clone(),
            text: String::new(),
            language: "go",
            method: "textDocument/diagnostic",
            params: json!({"textDocument":{"uri":uri.as_str()}}),
        };
        let expected = json!([{"message":"bad name"}]);
        for pull in [true, false] {
            let caps = if pull {
                json!({"diagnosticProvider":{"identifier":"go"}})
            } else {
                json!({})
            };
            let mut stream = Vec::new();
            send(
                &mut stream,
                json!({"jsonrpc":"2.0","id":1,"result":{"capabilities":caps}}),
            )
            .await
            .unwrap();
            if pull {
                send(
                    &mut stream,
                    json!({"jsonrpc":"2.0","id":2,"result":{"kind":"full","items":expected}}),
                )
                .await
                .unwrap();
            } else {
                for (path, version) in [
                    ("file:///other.go", 1),
                    (uri.as_str(), 0),
                    (uri.as_str(), 1),
                ] {
                    let items = if path == uri.as_str() && version == 1 {
                        expected.clone()
                    } else {
                        json!([])
                    };
                    send(
                        &mut stream,
                        json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                        "params":{"uri":path,"diagnostics":items,"version":version}}),
                    )
                    .await
                    .unwrap();
                }
            }
            let updated = json!([{"message":"changed"}]);
            if pull {
                send(
                    &mut stream,
                    json!({"jsonrpc":"2.0","id":3,"result":{"items":updated}}),
                )
                .await
                .unwrap();
            } else {
                for version in [json!(1), Value::Null, json!(2)] {
                    let items = if version == 2 { &updated } else { &expected };
                    send(
                        &mut stream,
                        json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics",
                        "params":{"uri":uri.as_str(),"diagnostics":items,"version":version}}),
                    )
                    .await
                    .unwrap();
                }
            }
            let mut client = Client::new(std::io::Cursor::new(stream), Vec::new());
            assert_eq!(client.execute(&query).await.unwrap(), expected);
            client.close(&uri).await.unwrap();
            assert_eq!(client.execute(&query).await.unwrap(), updated);
            assert!(client.next().await.unwrap_err().is::<io::Error>());
        }
    }
}

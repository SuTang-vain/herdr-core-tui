//! Read and write herdr-core documents through the `hc` CLI.
//!
//! Core stores opaque JSON documents (see `doc.get`/`doc.set` in `hc schema`)
//! that outlive any single client. The desktop app keeps its space/tab layout
//! there, so a core-native client can share the same structure instead of
//! keeping a private copy on disk.
//!
//! The transport is `hc connect`, which speaks the same JSON-RPC protocol over
//! stdin/stdout: one request line in, one response line out. That keeps this
//! working on every platform `hc` runs on and avoids a second socket client.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::Value;

/// Document written by the official desktop app; the shared layout.
pub(crate) const APP_DOC: &str = "herdr-app";
/// Document owned by this client, for state the app has no reason to read.

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DocSnapshot {
    pub value: Option<Value>,
    pub version: u64,
}

#[derive(Debug)]
pub(crate) struct DocStore {
    cli: OsString,
}

#[derive(Deserialize)]
struct DocGetResult {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    version: u64,
}

#[derive(Deserialize)]
struct DocSetResult {
    version: u64,
}

#[derive(Deserialize)]
struct RpcResponse {
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    message: String,
}

impl DocStore {
    pub(crate) fn from_env() -> Self {
        Self {
            cli: std::env::var_os("HERDR_CORE_CLI").unwrap_or_else(|| OsString::from("hc")),
        }
    }

    /// Run one JSON-RPC request through `hc connect`. Returns the raw result
    /// value; an RPC error becomes an `io::Error` carrying its message.
    fn call(&self, method: &str, params: Value) -> std::io::Result<Value> {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let mut child = Command::new(&self.cli)
            .arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("hc connect stdin is unavailable"))?;
        // hc connect reads one request per line and exits at EOF.
        if let Err(err) = Self::write_request(stdin, &request) {
            let _ = child.wait();
            return Err(err);
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("hc connect stdout is unavailable"))?;
        let mut line = String::new();
        let read = BufReader::new(stdout).read_line(&mut line);
        let stderr = child.stderr.take().map(|mut stderr| {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let status = child.wait()?;
        read?;
        if line.trim().is_empty() {
            let detail = stderr.unwrap_or_default();
            let detail = detail.trim();
            return Err(std::io::Error::other(format!(
                "core returned no response ({status}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }
        let response: RpcResponse = serde_json::from_str(line.trim())
            .map_err(|err| std::io::Error::other(format!("invalid core response: {err}")))?;
        if let Some(error) = response.error {
            return Err(std::io::Error::other(format!(
                "core rejected {}: {}",
                method, error.message
            )));
        }
        response
            .result
            .ok_or_else(|| std::io::Error::other(format!("core returned no result for {method}")))
    }

    pub(crate) fn write_request(mut stdin: impl Write, request: &Value) -> std::io::Result<()> {
        let mut line =
            serde_json::to_string(request).map_err(|err| std::io::Error::other(err.to_string()))?;
        line.push('\n');
        stdin.write_all(line.as_bytes())?;
        stdin.flush()
    }

    pub(crate) fn get(&self, name: &str) -> std::io::Result<DocSnapshot> {
        let result = self.call("doc.get", serde_json::json!({ "name": name }))?;
        let parsed: DocGetResult = serde_json::from_value(result).map_err(|err| {
            std::io::Error::other(format!("core returned an invalid document: {err}"))
        })?;
        Ok(DocSnapshot {
            value: parsed.value,
            version: parsed.version,
        })
    }

    /// Write a document, rejecting the write when `version` no longer matches
    /// what this client last read. Returns the new version.
    pub(crate) fn set(
        &self,
        name: &str,
        value: Option<&Value>,
        version: u64,
    ) -> std::io::Result<u64> {
        let result = self.call(
            "doc.set",
            serde_json::json!({
                "name": name,
                "value": value,
                "version": version,
            }),
        )?;
        let parsed: DocSetResult = serde_json::from_value(result).map_err(|err| {
            std::io::Error::other(format!("core returned an invalid write result: {err}"))
        })?;
        Ok(parsed.version)
    }

    /// Read-modify-write, re-reading when another client wrote in between.
    /// Returns the stored value and its version.
    pub(crate) fn update(
        &self,
        name: &str,
        mut transform: impl FnMut(Option<Value>) -> Value,
    ) -> std::io::Result<(Option<Value>, u64)> {
        for _ in 0..4 {
            let snapshot = self.get(name)?;
            let value = transform(snapshot.value);
            match self.set(name, Some(&value), snapshot.version) {
                Ok(version) => return Ok((Some(value), version)),
                Err(err) if err.to_string().contains("conflict") => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::other(format!(
            "document {name} kept changing; gave up after retries"
        )))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{DocSnapshot, DocStore, APP_DOC};
    use serde_json::{json, Value};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A fake `hc` that serves one document from a file, so tests never touch
    /// the real core. `python3` does the JSON parsing.
    fn fake_hc(dir: &Path) -> PathBuf {
        let path = dir.join("fake-hc");
        let state = dir.join("state.json");
        let script = r#"#!/usr/bin/env python3
import json, sys

state = "__STATE_PATH__"
try:
    stored = json.load(open(state))
except (OSError, ValueError):
    stored = {"version": 0, "value": None}

request = json.loads(sys.stdin.readline())
method = request["method"]
params = request.get("params", {})

def respond(result):
    print(json.dumps({"id": 1, "jsonrpc": "2.0", "result": result}), flush=True)

if method == "doc.get":
    respond({"value": stored.get("value"), "version": stored.get("version", 0)})
elif method == "doc.set":
    if params.get("version") != stored.get("version", 0):
        print(json.dumps({"id": 1, "jsonrpc": "2.0", "error": {"message": "conflict"}}), flush=True)
    else:
        version = stored.get("version", 0) + 1
        with open(state, "w") as handle:
            json.dump({"version": version, "value": params.get("value")}, handle)
        respond({"version": version})
else:
    print(json.dumps({"id": 1, "jsonrpc": "2.0", "error": {"message": "unknown method"}}), flush=True)
"#;
        let script = script.replace("__STATE_PATH__", &state.display().to_string());
        let mut file = std::fs::File::create(&path).expect("create fake hc");
        file.write_all(script.as_bytes()).expect("write fake hc");
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    fn temp_dir() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("herdr-doc-test-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn reads_and_writes_documents_through_the_cli() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).expect("create test dir");
        let fake = fake_hc(&dir);
        let store = DocStore { cli: fake.into() };

        let missing = store.get("herdr-tui").expect("missing document");
        assert_eq!(missing, DocSnapshot::default());

        let value = json!({"spaces": [{"id": "sp1", "name": "main"}]});
        let version = store.set("herdr-tui", Some(&value), 0).expect("write");
        assert_eq!(version, 1);

        let read = store.get("herdr-tui").expect("read back");
        assert_eq!(read.version, 1);
        assert_eq!(read.value, Some(value));
    }

    #[test]
    fn stale_writes_conflict_and_update_retries() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).expect("create test dir");
        let fake = fake_hc(&dir);
        let store = DocStore { cli: fake.into() };

        let first = json!({"spaces": []});
        store.set(APP_DOC, Some(&first), 0).expect("seed");
        // Another client advances the document behind our back.
        store
            .set(APP_DOC, Some(&json!({"spaces": ["theirs"]})), 1)
            .expect("other writer");

        let (stored, version) = store
            .update(APP_DOC, |current| {
                let mut value = current.expect("theirs is present");
                value["ours"] = json!(true);
                value
            })
            .expect("update should retry past the conflict");

        assert_eq!(version, 3);
        assert_eq!(
            stored
                .as_ref()
                .and_then(|v| v["spaces"].as_array())
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            stored.as_ref().and_then(|v| v["ours"].as_bool()),
            Some(true)
        );
    }

    #[test]
    fn a_missing_cli_reports_an_error_not_a_panic() {
        let store = DocStore {
            cli: "herdr-core-cli-that-does-not-exist".into(),
        };
        assert!(store.get(APP_DOC).is_err());
    }

    #[test]
    fn requests_are_single_line_json_rpc() {
        let request = json!({"jsonrpc":"2.0","id":1,"method":"doc.get","params":{"name":APP_DOC}});
        let mut out = Vec::new();
        super::DocStore::write_request(&mut out, &request).expect("write");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.ends_with('\n'));
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\"method\":\"doc.get\""));
    }

    #[test]
    fn parses_doc_shapes() {
        let value: Value = json!({"value": {"spaces": []}, "version": 7});
        let parsed: super::DocGetResult = serde_json::from_value(value).expect("parse");
        assert_eq!(parsed.version, 7);
        assert!(parsed.value.is_some());
        let empty: super::DocGetResult =
            serde_json::from_value(json!({"value": null})).expect("parse missing");
        assert_eq!(empty.version, 0);
        assert!(empty.value.is_none());
        let _ = Command::new("true").status();
    }
}

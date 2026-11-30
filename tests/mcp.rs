//! MCP server mode, driven over its real transports. The "cluster" is a small
//! fake API server, so none of this needs Kubernetes.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_devopscenter");

fn kube_dir(server: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {{ server: "{server}" }}
contexts:
- name: alpha
  context: {{ cluster: c, user: u }}
- name: beta
  context: {{ cluster: c, user: u }}
users:
- name: u
  user: {{ token: t }}
current-context: alpha
"#
    );
    std::fs::write(dir.path().join("config"), config).unwrap();
    dir
}

/// No cluster behind it: enough for everything that never calls one.
fn offline() -> tempfile::TempDir {
    kube_dir("http://127.0.0.1:1")
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Server {
    fn start(dir: &tempfile::TempDir, flags: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .arg("--kube-dir")
            .arg(dir.path())
            .arg("mcp")
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut me = Self {
            child,
            stdin,
            stdout,
            id: 0,
        };
        let init = me.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}),
        );
        assert!(
            init["result"]["capabilities"]["tools"].is_object(),
            "{init}"
        );
        me.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        me
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    /// Every stdout line must parse as JSON (R1).
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed"
            );
            let reply: Value = serde_json::from_str(&line).expect("non-MCP output on stdout");
            if reply["id"] == json!(id) {
                return reply;
            }
        }
    }

    fn tools(&mut self) -> Vec<Value> {
        self.request("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn tool_names(&mut self) -> BTreeSet<String> {
        self.tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// `(is_error, text)`.
    fn call(&mut self, tool: &str, args: Value) -> (bool, String) {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": args}));
        let result = &reply["result"];
        assert!(result.is_object(), "{reply}");
        (
            result["isError"].as_bool().unwrap_or(false),
            result["content"][0]["text"].as_str().unwrap().to_string(),
        )
    }

    /// Close stdin, wait, and return everything written to stderr.
    fn finish(mut self) -> String {
        drop(self.stdin.take());
        let output = self.child.wait_with_output().unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
}

const WRITE_TOOLS: [&str; 3] = ["create_namespace", "delete_namespace", "delete_pod"];

#[test]
fn stdio_initializes_and_lists_tools() {
    let dir = offline();
    let names = Server::start(&dir, &[]).tool_names();
    for expected in ["list_contexts", "pods", "view", "logs", "secret"] {
        assert!(
            names.contains(expected),
            "{expected} missing from {names:?}"
        );
    }
}

#[test]
fn write_and_exec_tools_are_hidden_by_default() {
    let dir = offline();
    let mut server = Server::start(&dir, &[]);
    let names = server.tool_names();
    for hidden in WRITE_TOOLS.iter().chain(["exec"].iter()) {
        assert!(!names.contains(*hidden), "{hidden} is listed");
    }
    let (is_error, text) = server.call(
        "delete_pod",
        json!({"context": "alpha", "namespace": "n", "pod": "p"}),
    );
    assert!(is_error && text.contains("unknown tool"), "{text}");
}

#[test]
fn each_flag_adds_only_its_tools() {
    let dir = offline();
    let read_only = Server::start(&dir, &[]).tool_names();
    let added = |flag| -> BTreeSet<String> {
        Server::start(&dir, &[flag])
            .tool_names()
            .difference(&read_only)
            .cloned()
            .collect()
    };
    assert_eq!(
        added("--allow-write"),
        WRITE_TOOLS.iter().map(|s| s.to_string()).collect()
    );
    assert_eq!(added("--allow-exec"), ["exec".to_string()].into());
}

#[test]
fn context_flag_limits_contexts() {
    let dir = offline();
    let mut server = Server::start(&dir, &["--context", "alpha"]);
    let (_, text) = server.call("list_contexts", json!({}));
    assert!(text.contains("alpha") && !text.contains("beta"), "{text}");
    let hidden = server.call("list_namespaces", json!({"context": "beta"}));
    let missing = server.call("list_namespaces", json!({"context": "nope"}));
    assert!(hidden.0 && missing.0);
    assert_eq!(
        hidden.1.replace("beta", "X"),
        missing.1.replace("nope", "X")
    );
}

#[test]
fn unknown_context_flag_stops_startup() {
    let dir = offline();
    let output = Command::new(BIN)
        .arg("--kube-dir")
        .arg(dir.path())
        .args(["mcp", "--context", "nope"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("nope"));
}

#[test]
fn annotations_mark_read_only_and_destructive() {
    let dir = offline();
    let tools = Server::start(&dir, &["--allow-write", "--allow-exec"]).tools();
    let hint = |name: &str, key: &str| {
        tools.iter().find(|t| t["name"] == name).unwrap()["annotations"][key].clone()
    };
    assert_eq!(hint("pods", "readOnlyHint"), true);
    assert_eq!(hint("delete_pod", "destructiveHint"), true);
    assert_eq!(hint("exec", "destructiveHint"), true);
    assert_eq!(hint("create_namespace", "destructiveHint"), false);
}

// ---- tool behavior, against a fake API server ----

use std::io::Read;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

type Requests = Arc<Mutex<Vec<String>>>;

fn status(code: u16, reason: &str) -> (u16, String) {
    let body = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                      "message": reason, "reason": reason, "code": code});
    (code, body.to_string())
}

fn list(kind: &str, items: Value) -> (u16, String) {
    (
        200,
        json!({"apiVersion": "v1", "kind": kind, "metadata": {}, "items": items}).to_string(),
    )
}

fn pod(name: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "Pod",
           "metadata": {"name": name, "namespace": "n"},
           "spec": {"containers": [{"name": "app", "image": "nginx:1"}]},
           "status": {"phase": "Running", "containerStatuses": [
               {"name": "app", "image": "nginx:1", "imageID": "", "ready": true,
                "restartCount": 0, "state": {"running": {}}}]}})
}

fn route(method: &str, path: &str) -> (u16, String) {
    let path = path.split('?').next().unwrap();
    match (method, path) {
        ("GET", "/api/v1/namespaces/n/pods") => list("PodList", json!([pod("web-0")])),
        ("GET" | "DELETE", "/api/v1/namespaces/n/pods/web-0") => (200, pod("web-0").to_string()),
        ("GET", "/api/v1/namespaces/n/pods/web-0/log") => (200, "one\ntwo\n".into()),
        ("GET", "/api/v1/namespaces/n/secrets/s") => (
            200,
            json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s"},
                   "data": {"password": "aHVudGVy"}})
            .to_string(),
        ),
        ("GET", "/api/v1/namespaces") => {
            list("NamespaceList", json!([{"metadata": {"name": "n"}}]))
        }
        ("GET", "/api/v1/namespaces/forbidden/pods") => status(403, "Forbidden"),
        _ => status(404, "NotFound"),
    }
}

fn fake_cluster() -> (tempfile::TempDir, Requests) {
    fake_cluster_with(route)
}

type Route = fn(&str, &str) -> (u16, String);

fn fake_cluster_with(route: Route) -> (tempfile::TempDir, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                loop {
                    let mut first = String::new();
                    if reader.read_line(&mut first).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        let header = header.to_ascii_lowercase();
                        if let Some(v) = header.strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                        if header.trim().is_empty() {
                            break;
                        }
                    }
                    reader.read_exact(&mut vec![0; length]).unwrap();
                    let mut words = first.split_whitespace();
                    let (method, path) = (words.next().unwrap(), words.next().unwrap());
                    seen.lock().unwrap().push(format!("{method} {path}"));
                    let (code, body) = route(method, path);
                    write!(
                        reader.get_mut(),
                        "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            });
        }
    });
    (kube_dir(&url), requests)
}

fn on(extra: Value) -> Value {
    let mut args = json!({"context": "alpha", "namespace": "n"});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    args
}

#[test]
fn pod_position_is_not_a_selector() {
    let (dir, requests) = fake_cluster();
    let (is_error, text) = Server::start(&dir, &[]).call("describe", on(json!({"pod": "0.0"})));
    assert!(is_error, "{text}");
    assert_eq!(
        *requests.lock().unwrap(),
        ["GET /api/v1/namespaces/n/pods/0.0"]
    );
}

#[test]
fn bad_arguments_are_errors() {
    let (dir, _) = fake_cluster();
    let mut server = Server::start(&dir, &[]);
    for (tool, args) in [
        ("logs", on(json!({"pod": "web-0", "previuos": true}))),
        ("logs", on(json!({"pod": "web-0", "previous": "true"}))),
        ("logs", on(json!({"pod": "web-0", "tail_lines": 0}))),
        ("logs", on(json!({"pod": "web-0", "name_filter": "web"}))),
        ("logs", on(json!({}))),
        ("pods", on(json!({"filter": "web", "unhealthy": true}))),
        ("view", json!({"context": "alpha", "name": "describe-node"})),
        ("view", json!({"context": "alpha", "name": "nope"})),
    ] {
        let (is_error, text) = server.call(tool, args.clone());
        assert!(is_error, "{tool} {args} gave {text}");
    }
}

#[test]
fn traversal_names_never_reach_the_cluster() {
    let (dir, requests) = fake_cluster();
    let mut server = Server::start(&dir, &[]);
    for (tool, args) in [
        ("configmap", on(json!({"name": "../secrets/s"}))),
        ("describe", on(json!({"pod": "web-0/log"}))),
        (
            "events",
            json!({"context": "alpha", "namespace": "n/secrets"}),
        ),
    ] {
        assert!(server.call(tool, args).0, "{tool}");
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn secret_returns_lengths_only() {
    let (dir, _) = fake_cluster();
    let (is_error, text) = Server::start(&dir, &[]).call("secret", on(json!({"name": "s"})));
    assert!(!is_error && text.contains("<6 bytes>"), "{text}");
    assert!(!text.contains("hunter") && !text.contains("aHVudGVy"));
}

#[test]
fn not_found_and_forbidden_are_errors_empty_is_not() {
    let (dir, _) = fake_cluster();
    let mut server = Server::start(&dir, &[]);
    assert!(server.call("configmap", on(json!({"name": "gone"}))).0);
    assert!(server.call("endpoints", on(json!({"service": "gone"}))).0);
    let forbidden = server.call(
        "pods",
        json!({"context": "alpha", "namespace": "forbidden"}),
    );
    assert!(
        forbidden.0 && forbidden.1.contains("Forbidden"),
        "{forbidden:?}"
    );
    let none = server.call("search", json!({"context": "alpha", "term": "zzz"}));
    assert_eq!(none, (false, "[]".to_string()));
}

#[test]
fn pods_has_no_index_column() {
    let (dir, _) = fake_cluster();
    let (_, text) = Server::start(&dir, &[]).call("pods", on(json!({})));
    let rows: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rows[0]["Pod"], "web-0");
    assert!(rows[0].get("N°").is_none(), "{text}");
}

#[test]
fn logs_sends_tail_lines_500_by_default() {
    let (dir, requests) = fake_cluster();
    let (is_error, text) = Server::start(&dir, &[]).call("logs", on(json!({"pod": "web-0"})));
    assert_eq!((is_error, text.as_str()), (false, "one\ntwo\n"));
    assert!(requests.lock().unwrap()[0].contains("tailLines=500"));
}

#[test]
fn every_call_writes_one_audit_line_without_results() {
    let (dir, _) = fake_cluster();
    let mut server = Server::start(&dir, &[]);
    server.call("logs", on(json!({"pod": "web-0"})));
    server.call("exec", on(json!({"pod": "web-0", "command": "x"})));
    let stderr = server.finish();
    let audit: Vec<&str> = stderr.lines().filter(|l| l.starts_with("audit ")).collect();
    assert_eq!(audit.len(), 2, "{stderr}");
    assert!(audit[0].contains(r#"tool="logs""#) && audit[0].contains(r#"target="web-0""#));
    assert!(audit[0].ends_with("outcome=ok") && audit[1].ends_with("outcome=error"));
    assert!(!stderr.contains("two"), "result content in {stderr}");
}

// ---- write and exec tools ----

#[test]
fn delete_pod_deletes_exactly_the_named_pod() {
    let (dir, requests) = fake_cluster();
    let mut server = Server::start(&dir, &["--allow-write"]);
    let (is_error, text) = server.call("delete_pod", on(json!({"pod": "web-0"})));
    assert!(!is_error, "{text}");
    assert_eq!(
        *requests.lock().unwrap(),
        ["DELETE /api/v1/namespaces/n/pods/web-0?"]
    );
}

#[test]
fn delete_pod_of_unknown_name_or_position_is_an_error() {
    let (dir, requests) = fake_cluster();
    let mut server = Server::start(&dir, &["--allow-write"]);
    assert!(server.call("delete_pod", on(json!({"pod": "web-9"}))).0);
    assert!(server.call("delete_pod", on(json!({"pod": "0.0"}))).0);
    // Only the names asked for were ever addressed.
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.contains("/pods/web-9") || r.contains("/pods/0.0")));
}

#[test]
fn create_existing_and_delete_missing_namespace_are_errors() {
    let (dir, requests) = fake_cluster();
    let mut server = Server::start(&dir, &["--allow-write"]);
    let name = |n: &str| json!({"context": "alpha", "name": n});
    assert!(server.call("create_namespace", name("n")).0);
    assert!(server.call("delete_namespace", name("gone")).0);
    assert!(requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.starts_with("GET ")));
}

// ---- Streamable HTTP ----

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

struct Http {
    child: Child,
    addr: String,
    stderr: Arc<Mutex<String>>,
}

impl Drop for Http {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Http {
    fn start(dir: &tempfile::TempDir, flags: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .arg("--kube-dir")
            .arg(dir.path())
            .args(["mcp", "--http", "127.0.0.1:0", "--context", "alpha"])
            .args(flags)
            // A trailing newline, as `$(cat file)`-style env files leave.
            .env("DEVOPSCENTER_MCP_TOKEN", format!("{TOKEN}\n"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let stderr = Arc::new(Mutex::new(String::new()));
        let addr = loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0, "server exited");
            stderr.lock().unwrap().push_str(&line);
            if let Some(rest) = line.trim().strip_prefix("listening on http://") {
                break rest.strip_suffix("/mcp").unwrap().to_string();
            }
        };
        let log = stderr.clone();
        std::thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                log.lock().unwrap().push_str(&format!("{line}\n"));
            }
        });
        Self {
            child,
            addr,
            stderr,
        }
    }

    /// `(status, body)` of a `tools/call` for `list_contexts`.
    fn post(&self, host: Option<&str>, token: Option<&str>, origin: Option<&str>) -> (u16, String) {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "list_contexts", "arguments": {}}})
        .to_string();
        let mut request = format!(
            "POST /mcp HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: 2025-06-18\r\nContent-Length: {}\r\nConnection: close\r\n",
            host.unwrap_or(&self.addr),
            body.len()
        );
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(origin) = origin {
            request.push_str(&format!("Origin: {origin}\r\n"));
        }
        request.push_str("\r\n");
        request.push_str(&body);
        let mut stream = std::net::TcpStream::connect(&self.addr).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        let code = reply.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = reply.split_once("\r\n\r\n").unwrap().1.to_string();
        (code, body)
    }
}

#[test]
fn http_refuses_to_start_without_token_or_context() {
    let dir = offline();
    for (token, flags) in [
        (None, vec!["--context", "alpha"]),
        (Some("short"), vec!["--context", "alpha"]),
        (Some(TOKEN), vec![]),
    ] {
        let mut command = Command::new(BIN);
        command
            .arg("--kube-dir")
            .arg(dir.path())
            .args(["mcp", "--http", "127.0.0.1:0"])
            .args(&flags)
            .env_remove("DEVOPSCENTER_MCP_TOKEN");
        if let Some(token) = token {
            command.env("DEVOPSCENTER_MCP_TOKEN", token);
        }
        let mut child = command.stderr(Stdio::null()).spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                panic!("started with token {token:?} and {flags:?}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(!status.success());
    }
}

#[test]
fn missing_or_wrong_token_is_401_and_token_never_logged() {
    let dir = offline();
    let server = Http::start(&dir, &["--log-level", "trace"]);
    assert_eq!(server.post(None, None, None).0, 401);
    assert_eq!(server.post(None, Some(&"x".repeat(32)), None).0, 401);
    assert_eq!(server.post(None, Some(&TOKEN[..31]), None).0, 401);
    let (code, body) = server.post(None, Some(TOKEN), None);
    assert_eq!(code, 200, "{body}");
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!server.stderr.lock().unwrap().contains(TOKEN));
}

#[test]
fn foreign_host_or_origin_is_403() {
    let dir = offline();
    let server = Http::start(&dir, &["--allowed-host", "mcp.example.test"]);
    let ok = Some(TOKEN);
    assert_eq!(server.post(Some("evil.example"), ok, None).0, 403);
    assert_eq!(server.post(None, ok, Some("http://evil.example")).0, 403);
    assert_eq!(server.post(None, ok, Some("null")).0, 403);
    assert_eq!(server.post(Some("mcp.example.test"), ok, None).0, 200);
    assert_eq!(
        server.post(None, ok, Some("https://mcp.example.test")).0,
        200
    );
    assert_eq!(server.post(None, ok, Some("http://localhost:3000")).0, 200);
}

#[test]
fn http_and_stdio_return_the_same_result() {
    let dir = offline();
    let (_, stdio) = Server::start(&dir, &["--context", "alpha"]).call("list_contexts", json!({}));
    let (code, body) = Http::start(&dir, &[]).post(None, Some(TOKEN), None);
    assert_eq!(code, 200, "{body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], stdio.as_str());
}

// ---- final review findings ----

fn two_pods(method: &str, path: &str) -> (u16, String) {
    let bare = path.split('?').next().unwrap();
    match bare {
        "/api/v1/namespaces/n/pods" => list("PodList", json!([pod("web-0"), pod("web-1")])),
        "/api/v1/namespaces/n/pods/web-0/log" => (200, "boot ok\n".into()),
        "/api/v1/namespaces/n/pods/web-1/log" => status(403, "Forbidden"),
        "/api/v1/namespaces/n/configmaps/c" => (
            200,
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "c"},
                   "data": {"k": "topsecretvalue"}})
            .to_string(),
        ),
        "/api/v1/namespaces" => list(
            "NamespaceList",
            json!([{"metadata": {"name": "n"}}, {"metadata": {"name": "forbidden"}}]),
        ),
        _ => route(method, path),
    }
}

fn all_forbidden(_: &str, path: &str) -> (u16, String) {
    match path.split('?').next().unwrap() {
        "/api/v1/namespaces/n/pods" => list("PodList", json!([pod("web-0")])),
        "/api/v1/namespaces" => list("NamespaceList", json!([{"metadata": {"name": "n2"}}])),
        _ => status(403, "Forbidden"),
    }
}

fn big_logs(method: &str, path: &str) -> (u16, String) {
    let bare = path.split('?').next().unwrap();
    for name in ["web-0", "web-1"] {
        if bare == format!("/api/v1/namespaces/n/pods/{name}/log") {
            let junk = format!("{}\n", "x".repeat(1023)).repeat(1024);
            return (200, format!("needle {name}\n{junk}newest {name}\n"));
        }
    }
    two_pods(method, path)
}

#[test]
fn failed_log_reads_are_not_success() {
    let (dir, _) = fake_cluster_with(all_forbidden);
    let mut server = Server::start(&dir, &[]);
    for args in [
        on(json!({"name_filter": "web"})),
        on(json!({"name_filter": "web", "filter": "panic"})),
    ] {
        let (is_error, text) = server.call("logs", args);
        assert!(is_error && text.contains("web-0"), "{text}");
    }
}

#[test]
fn partial_log_failures_survive_the_line_filter() {
    let (dir, _) = fake_cluster_with(two_pods);
    let (is_error, text) =
        Server::start(&dir, &[]).call("logs", on(json!({"name_filter": "web", "filter": "boot"})));
    assert!(!is_error, "{text}");
    assert!(text.contains("web-0/app: boot ok"), "{text}");
    assert!(
        text.contains("web-1") && text.contains("Forbidden"),
        "{text}"
    );
}

#[test]
fn empty_name_filter_is_an_error() {
    let (dir, requests) = fake_cluster();
    let mut server = Server::start(&dir, &[]);
    assert!(server.call("logs", on(json!({"name_filter": ""}))).0);
    assert!(server.call("labels", on(json!({"name_filter": ""}))).0);
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn big_logs_keep_every_pods_newest_lines_and_filter_before_truncating() {
    let (dir, _) = fake_cluster_with(big_logs);
    let mut server = Server::start(&dir, &[]);
    let (_, text) = server.call("logs", on(json!({"name_filter": "web"})));
    assert!(text.len() <= 262_144 && text.contains("truncated"));
    assert!(text.contains("newest web-0") && text.contains("newest web-1"));
    for args in [
        on(json!({"name_filter": "web", "filter": "needle"})),
        on(json!({"pod": "web-0", "filter": "needle"})),
    ] {
        let (_, text) = server.call("logs", args);
        assert!(text.contains("needle web-0"), "{}", text.len());
    }
}

#[test]
fn search_reports_namespaces_it_could_not_read() {
    let (dir, _) = fake_cluster_with(two_pods);
    let term = json!({"context": "alpha", "term": "web"});
    let (is_error, text) = Server::start(&dir, &[]).call("search", term.clone());
    assert!(!is_error, "{text}");
    assert!(text.contains(r#""n""#) && text.contains("incomplete") && text.contains("forbidden"));

    let (dir, _) = fake_cluster_with(all_forbidden);
    let (is_error, text) = Server::start(&dir, &[]).call("search", term);
    assert!(is_error, "{text}");
}

#[test]
fn changes_are_audited_before_they_run() {
    let (dir, _) = fake_cluster();
    let mut server = Server::start(&dir, &["--allow-write"]);
    server.call("delete_pod", on(json!({"pod": "web-0"})));
    let stderr = server.finish();
    let audit: Vec<&str> = stderr.lines().filter(|l| l.starts_with("audit ")).collect();
    assert_eq!(audit.len(), 2, "{stderr}");
    assert!(audit[0].ends_with("outcome=started") && audit[1].ends_with("outcome=ok"));
}

#[test]
fn debug_logging_never_prints_results() {
    let (dir, _) = fake_cluster_with(two_pods);
    let mut child = Command::new(BIN)
        .arg("--kube-dir")
        .arg(dir.path())
        .arg("mcp")
        .env("RUST_LOG", "debug")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "t", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "configmap", "arguments": on(json!({"name": "c"}))}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    let mut replies = String::new();
    while !replies.contains("topsecretvalue") {
        assert!(stdout.read_line(&mut replies).unwrap() > 0, "{replies}");
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("topsecretvalue"), "{stderr}");
}

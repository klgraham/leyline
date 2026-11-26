use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const LEYLINE: &str = env!("CARGO_BIN_EXE_leyline");
const TIMEOUT: Duration = Duration::from_secs(10);

fn new_repo() -> TempDir {
    let repo = TempDir::new().unwrap();
    git(repo.path(), &["init", "-q"]);
    repo
}

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn json_uses_git_and_resolves_python_import_roots_in_order() {
    let repo = new_repo();
    let root = repo.path();
    for directory in ["lib", "src"] {
        fs::create_dir(root.join(directory)).unwrap();
        fs::write(
            root.join(directory).join("package.py"),
            "def global_entry(): pass\n",
        )
        .unwrap();
    }
    fs::write(root.join(".gitignore"), "ignored*.py\n").unwrap();
    fs::write(root.join("ignored_untracked.py"), "").unwrap();
    fs::write(root.join("ignored_tracked.py"), "").unwrap();
    git(root, &["add", "-f", "ignored_tracked.py"]);
    fs::write(root.join("main.py"), "import package\n").unwrap();
    fs::write(root.join("broken.jsx"), "export const = 3;\n").unwrap();
    fs::write(
        root.join("space and 日本語.mjs"),
        "export const answer = 42;\n",
    )
    .unwrap();
    #[cfg(unix)]
    let _outside = {
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("outside.py"), "outside = True\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("outside.py"), root.join("outside.py"))
            .unwrap();
        outside
    };

    let result = Command::new(LEYLINE)
        .current_dir(root.join("lib"))
        .args([
            "--source-root",
            "lib",
            "--source-root",
            "src",
            "--source-root",
            ".",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let graph: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(graph["schema_version"], 2);
    assert_eq!(graph["revision"], 1);
    assert!(graph["scan_error"].is_null());
    assert!(graph["scanned_at"].as_str().unwrap().ends_with('Z'));
    let nodes = graph["nodes"].as_array().unwrap();
    let ids = nodes
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(ids.contains(&"ignored_tracked.py"));
    assert!(!ids.contains(&"ignored_untracked.py"));
    assert!(!ids.contains(&"outside.py"));
    assert!(ids.iter().any(|path| path.starts_with("space and ")));
    assert!(
        nodes
            .iter()
            .find(|node| node["id"] == "broken.jsx")
            .unwrap()["parse_error"]
            .is_string()
    );
    assert_eq!(
        graph["edges"],
        serde_json::json!([{"importer": "main.py", "dependency": "lib/package.py"}])
    );
    assert_eq!(graph["changes"]["added"], serde_json::json!(ids));

    for flags in [
        ["--interval", "NaN"],
        ["--port", "65536"],
        ["--source-root", "../outside"],
    ] {
        let result = Command::new(LEYLINE)
            .current_dir(root)
            .arg("--json")
            .args(flags)
            .output()
            .unwrap();
        assert!(!result.status.success(), "accepted invalid {flags:?}");
    }
}

struct RunningServer(Child);

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch_server(root: &Path) -> (RunningServer, SocketAddr) {
    let mut child = RunningServer(
        Command::new(LEYLINE)
            .current_dir(root)
            .args([".", "--interval", "0.05"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut url = String::new();
        let result = BufReader::new(stdout).read_line(&mut url).map(|_| url);
        let _ = tx.send(result);
    });
    let url = rx.recv_timeout(TIMEOUT).unwrap().unwrap();
    let address: SocketAddr = url.trim().strip_prefix("http://").unwrap().parse().unwrap();
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0);
    (child, address)
}

struct HttpResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn get(address: SocketAddr, path: &str, host: &str, extra: &str) -> HttpResponse {
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(stream, "GET {path} HTTP/1.0\r\nHost: {host}\r\n{extra}\r\n").unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let end = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let header_text = std::str::from_utf8(&bytes[..end]).unwrap();
    let mut lines = header_text.lines();
    let status = lines
        .next()
        .unwrap()
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    HttpResponse {
        status,
        headers,
        body: bytes.split_off(end + 4),
    }
}

fn wait_for_graph(address: SocketAddr, host: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let response = get(address, "/api/graph", host, "");
        assert_eq!(response.status, 200);
        let graph = serde_json::from_slice(&response.body).unwrap();
        if ready(&graph) {
            return graph;
        }
        assert!(Instant::now() < deadline, "graph update was not published");
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn serves_embedded_ui_and_atomic_source_revisions() {
    let repo = new_repo();
    let root = repo.path();
    let original =
        b"#!/usr/bin/env python3\r# coding: latin-1\rdef reader():\r    return \"caf\xe9\"\r";
    fs::write(root.join("reader.py"), original).unwrap();
    fs::write(root.join("invalid.py"), b"label = \"\xff\"\n").unwrap();
    let (_server, addr) = launch_server(root);
    let host = addr.to_string();

    for asset in ["/", "/style.css", "/graph.js", "/app.js", "/icon.svg"] {
        let response = get(addr, asset, &host, "");
        assert_eq!(response.status, 200, "{asset}");
        assert!(!response.body.is_empty(), "{asset}");
        assert_eq!(response.headers["x-content-type-options"], "nosniff");
        assert!(response.headers.contains_key("content-security-policy"));
    }
    assert_eq!(get(addr, "/api/graph", "example.com", "").status, 400);
    let first = get(addr, "/api/graph", &host, "");
    assert_eq!(first.status, 200);
    let first_graph: Value = serde_json::from_slice(&first.body).unwrap();
    let nodes = first_graph["nodes"].as_array().unwrap();
    let original_digest = nodes[1]["sha256"].as_str().unwrap();
    assert_eq!(original_digest, format!("{:x}", Sha256::digest(original)));
    let old_path = format!("/api/source/{original_digest}");
    let latin1 = get(addr, &old_path, &host, "");
    assert_eq!(latin1.status, 200);
    assert_eq!(
        latin1.body,
        "#!/usr/bin/env python3\r# coding: latin-1\rdef reader():\r    return \"café\"\r"
            .as_bytes()
    );
    assert_eq!(nodes[1]["definitions"][0]["line"], 3);
    let invalid_source = format!("/api/source/{}", nodes[0]["sha256"].as_str().unwrap());
    assert_eq!(get(addr, &invalid_source, &host, "").status, 422);
    assert_eq!(get(addr, "/api/source/reader.py", &host, "").status, 404);

    let etag = &first.headers["etag"];
    assert_eq!(etag, &format!("\"{:x}\"", Sha256::digest(&first.body)));
    let same = get(
        addr,
        "/api/graph",
        &host,
        &format!("If-None-Match: {etag}\r\n"),
    );
    assert_eq!(same.status, 304);
    assert_eq!(same.headers["etag"], *etag);
    assert!(same.body.is_empty());

    let index = root.join(".git/index");
    fs::write(&index, b"corrupt index").unwrap();
    let paused = wait_for_graph(addr, &host, |graph| graph["scan_error"].is_string());
    assert_eq!(paused["revision"], first_graph["revision"]);
    assert_eq!(paused["nodes"], first_graph["nodes"]);
    assert_eq!(get(addr, &old_path, &host, "").body, latin1.body);
    fs::remove_file(index).unwrap();
    assert_eq!(
        wait_for_graph(addr, &host, |graph| graph["scan_error"].is_null()),
        first_graph
    );

    let update = b"label = \"updated\"\n";
    fs::write(root.join("reader.tmp"), update).unwrap();
    fs::rename(root.join("reader.tmp"), root.join("reader.py")).unwrap();
    let digest = format!("{:x}", Sha256::digest(update));
    let next = wait_for_graph(addr, &host, |graph| graph["nodes"][1]["sha256"] == digest);
    assert_eq!(next["revision"], 2);
    assert_eq!(
        next["changes"]["modified"],
        serde_json::json!(["reader.py"])
    );
    let new_source = get(addr, &format!("/api/source/{digest}"), &host, "");
    assert_eq!(new_source.status, 200);
    assert_eq!(new_source.body, update);
    assert_eq!(get(addr, &old_path, &host, "").status, 404);
}

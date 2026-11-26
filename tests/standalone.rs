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
        serde_json::json!([{"importer": "main.py", "dependency": "lib/package.py", "lines": [1]}])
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
    launch_server_on(root, 0)
}

fn launch_server_on(root: &Path, port: u16) -> (RunningServer, SocketAddr) {
    launch_server_with_cache(root, port, None)
}

fn launch_server_with_cache(
    root: &Path,
    port: u16,
    cache: Option<&Path>,
) -> (RunningServer, SocketAddr) {
    let mut command = Command::new(LEYLINE);
    if let Some(cache) = cache {
        command.env("LEYLINE_CACHE_DIR", cache);
    }
    let mut child = RunningServer(
        command
            .current_dir(root)
            .args([".", "--interval", "0.05", "--port", &port.to_string()])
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
    let small = get(addr, "/api/browser", &host, "");
    assert_eq!(small.status, 200);
    assert_eq!(small.body, first.body);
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

#[test]
fn paged_browser_follows_connections_to_off_page_files() {
    let repo = new_repo();
    let root = repo.path();
    fs::write(
        root.join("a_caller.py"),
        "from z_target import endpoint\n\ndef caller():\n    return endpoint()\n",
    )
    .unwrap();
    for number in 0..60 {
        fs::write(root.join(format!("b{number:02}.py")), "pass\n").unwrap();
    }
    let mut target = String::from("def endpoint():\n    return True\n");
    for number in 0..55 {
        target.push_str(&format!(
            "\ndef peer_{number:02}():\n    return endpoint()\n"
        ));
    }
    fs::write(root.join("z_target.py"), target).unwrap();
    let (_server, addr) = launch_server(root);
    let host = addr.to_string();
    let json = |path: &str| {
        let response = get(addr, path, &host, "");
        assert_eq!(response.status, 200, "{path}");
        serde_json::from_slice::<Value>(&response.body).unwrap()
    };

    let first = json("/api/browser");
    assert_eq!(first["nodes"].as_array().unwrap().len(), 40);
    assert_eq!(first["browser"]["modules"], 62);
    assert_eq!(first["browser"]["next_offset"], 40);
    assert!(
        !first["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "z_target.py")
    );
    let second = json("/api/browser?offset=40");
    assert_eq!(second["nodes"].as_array().unwrap().len(), 22);
    assert!(second["browser"]["symbols_omitted"].as_bool().unwrap());
    assert!(second["browser"]["next_offset"].is_null());
    let etag = get(addr, "/api/browser?offset=0", &host, "").headers["etag"].clone();
    let conditional = format!("If-None-Match: {etag}\r\n");
    assert_eq!(
        get(addr, "/api/browser?offset=0", &host, &conditional).status,
        304
    );
    assert_eq!(
        get(addr, "/api/browser?offset=40", &host, &conditional).status,
        200
    );
    let full = json("/api/graph");
    assert_eq!(full["nodes"].as_array().unwrap().len(), 62);
    assert!(full.get("browser").is_none());

    let entity_url = |id: &Value| {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("id", id.as_str().unwrap())
            .finish();
        format!("/api/browser/focus?{query}")
    };
    let caller = json("/api/browser/search?query=caller+function");
    let caller = json(&entity_url(&caller["items"][0]["id"]));
    assert_eq!(caller["entity"]["name"], "caller");
    assert_eq!(
        caller["outgoing"]["items"][0]["lines"],
        serde_json::json!([4])
    );
    let peer = &caller["outgoing"]["items"][0]["peer"];
    assert_eq!(peer["file"], "z_target.py");
    let focus = entity_url(&peer["id"]);
    let endpoint = json(&focus);
    assert_eq!(endpoint["entity"]["name"], "endpoint");
    assert!(endpoint["file"]["sha256"].is_string());
    assert_eq!(endpoint["incoming"]["total"], 57);
    assert_eq!(endpoint["incoming"]["items"].as_array().unwrap().len(), 50);
    assert_eq!(endpoint["incoming"]["next_offset"], 50);

    let last = json(&format!("{focus}&incoming_offset=50"));
    assert_eq!(last["incoming"]["items"].as_array().unwrap().len(), 7);
    assert!(last["incoming"]["next_offset"].is_null());
    let target = json("/api/browser/focus?id=z_target.py&members_offset=50");
    assert_eq!(target["members"]["total"], 56);
    assert_eq!(target["members"]["items"].as_array().unwrap().len(), 6);
    assert!(target["members"]["next_offset"].is_null());
}

#[test]
fn browser_validator_changes_when_the_server_restarts_on_the_same_port() {
    let original = new_repo();
    fs::write(original.path().join("old.py"), "def old(): pass\n").unwrap();
    let (server, address) = launch_server(original.path());
    let host = address.to_string();
    let first = get(address, "/api/browser", &host, "");
    let condition = format!("If-None-Match: {}\r\n", first.headers["etag"]);
    assert_eq!(get(address, "/api/browser", &host, &condition).status, 304);
    drop(server);

    let replacement = new_repo();
    fs::write(replacement.path().join("new.py"), "def new(): pass\n").unwrap();
    let (_server, restarted) = launch_server_on(replacement.path(), address.port());
    assert_eq!(restarted, address);
    let second = get(address, "/api/browser", &host, &condition);
    assert_eq!(second.status, 200);
    assert_ne!(second.headers["etag"], first.headers["etag"]);
    assert_ne!(
        second.headers["x-leyline-instance"],
        first.headers["x-leyline-instance"]
    );
    let first: Value = serde_json::from_slice(&first.body).unwrap();
    let second: Value = serde_json::from_slice(&second.body).unwrap();
    assert_eq!(first["revision"], second["revision"]);
    assert_eq!(second["nodes"][0]["id"], "new.py");
}

#[test]
fn browser_serves_assets_while_a_graph_request_waits_for_the_initial_scan() {
    let repo = new_repo();
    let cache = TempDir::new().unwrap();
    let initial = Command::new(LEYLINE)
        .arg(repo.path())
        .arg("--json")
        .env("LEYLINE_CACHE_DIR", cache.path())
        .output()
        .unwrap();
    assert!(initial.status.success());
    let index = fs::read_dir(cache.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "sqlite3"))
        .unwrap();
    let mut db = rusqlite::Connection::open(index).unwrap();
    let lock = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    fs::write(repo.path().join("new.py"), "def found(): pass\n").unwrap();
    let (_server, address) = launch_server_with_cache(repo.path(), 0, Some(cache.path()));
    let host = address.to_string();
    let waiting_host = host.clone();
    let pending = thread::spawn(move || get(address, "/api/graph", &waiting_host, ""));
    let state = get(address, "/api/browser?startup=1", &host, "");
    assert_eq!(state.status, 202);
    assert_eq!(
        serde_json::from_slice::<Value>(&state.body).unwrap()["indexing"],
        "collecting"
    );
    assert_eq!(get(address, "/", &host, "").status, 200);
    assert!(!pending.is_finished());
    lock.commit().unwrap();
    let graph = pending.join().unwrap();
    assert_eq!(graph.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&graph.body).unwrap()["symbols"][1]["name"],
        "found"
    );
}

#[test]
fn browser_questions_filter_before_paging_and_changes_pin_the_source() {
    let repo = new_repo();
    let root = repo.path();
    fs::write(
        root.join("pricing.py"),
        "def score():\n    return 41\n\ndef quote():\n    return score()\n",
    )
    .unwrap();
    fs::write(
        root.join("checkout.py"),
        "from pricing import quote\n\ndef checkout():\n    return quote()\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "pricing",
        ],
    );
    let mut changed = String::from("def quote():\n    return 42\n");
    for i in 0..55 {
        changed.push_str(&format!("\ndef local_{i}(): return quote()\n"));
    }
    fs::write(root.join("pricing.py"), changed).unwrap();
    let (server, addr) = launch_server(root);
    let json = |addr: SocketAddr, path: &str| -> Value {
        let r = get(addr, path, &addr.to_string(), "");
        assert_eq!(
            r.status,
            200,
            "{path}: {}",
            String::from_utf8_lossy(&r.body)
        );
        serde_json::from_slice(&r.body).unwrap()
    };
    let calls = "/api/browser/calls?id=pricing.py::quote&query=";
    let callers = json(addr, &format!("{calls}external_callers"));
    assert_eq!(callers["total"], 1);
    assert_eq!(callers["items"][0]["peer"]["id"], "checkout.py::checkout");
    assert_eq!(callers["items"][0]["line"], 4);
    assert_eq!(
        json(addr, &format!("{calls}callers&offset=50"))["items"]
            .as_array()
            .unwrap()
            .len(),
        6
    );

    let report = json(addr, "/api/browser/impact");
    let commit = report["base_commit"].as_str().unwrap();
    let query = format!("/api/browser/impact?side=base&commit={commit}");
    let changed_score = json(addr, &format!("{query}&id=pricing.py::score"));
    assert!(
        changed_score["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "checkout.py::checkout"
                && row["witness"].as_array().unwrap().len() == 2)
    );
    drop(server);
    let (_restarted, addr) = launch_server(root);
    let excerpt = json(addr, &format!("{query}&id=pricing.py::quote&line=5"));
    assert_eq!(excerpt["lines"][4], "    return score()");

    let revision = report["revision"].as_u64().unwrap();
    fs::write(root.join("pricing.py"), "def quote(): return 43\n").unwrap();
    wait_for_graph(addr, &addr.to_string(), |g| {
        g["revision"].as_u64().unwrap() > revision
    });
    let stale = format!(
        "/api/browser/impact?side=worktree&revision={revision}&id=pricing.py::quote&line=1"
    );
    assert_eq!(get(addr, &stale, &addr.to_string(), "").status, 409);

    fs::create_dir(root.join(".leyline")).unwrap();
    fs::write(
        root.join(".leyline/views.json"),
        r#"[{"title":"External","kind":"function","query":"external_callers"}]"#,
    )
    .unwrap();
    assert_eq!(json(addr, "/api/browser/views")[0]["title"], "External");
    fs::write(root.join(".leyline/views.json"), "[{}]").unwrap();
    assert_eq!(
        get(addr, "/api/browser/views", &addr.to_string(), "").status,
        422
    );
}

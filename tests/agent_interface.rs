use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const INITIAL: &str = "def helper():\n    return 1\n\ndef caller():\n    return helper()\n";

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo(root: &Path) -> std::path::PathBuf {
    let repo = root.join("mcp");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("worker.py"), INITIAL).unwrap();
    git(&repo, &["add", "worker.py"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "baseline",
        ],
    );
    git(&repo, &["tag", "baseline"]);
    repo
}

struct Client {
    child: Child,
    input: ChildStdin,
    output: Receiver<String>,
    next_id: u32,
}

impl Client {
    fn start(repo: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_leyline"));
        command.arg(repo);
        Self::launch(command)
    }

    fn launch(mut command: Command) -> Self {
        let mut child = command
            .arg("--mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            output,
            next_id: 0,
        };
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(init["result"]["serverInfo"]["name"], "leyline");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        writeln!(&mut self.input, "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        self.send(
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}),
        );
        let line = self.output.recv_timeout(Duration::from_secs(15)).unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["id"], self.next_id, "{value}");
        value
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let message = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert_eq!(message["result"]["isError"], false, "{message}");
        let text: Value =
            serde_json::from_str(message["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(text, message["result"]["structuredContent"]);
        text
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_lists_tools_and_reads_the_current_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(tmp.path());
    let mut client = Client::start(&repo);
    let list = client.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: std::collections::BTreeSet<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["blast_radius", "references", "search_symbols"].into()
    );
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true)
    );

    let search = client.call("search_symbols", json!({"query": "HELPER"}));
    assert_eq!(search["total"], 1);
    assert_eq!(search["symbols"][0]["file"], "worker.py");
    assert_eq!(search["symbols"][0]["line"], 1);
    let helper = &search["symbols"][0]["id"];
    let refs = client.call(
        "references",
        json!({"symbol_id": helper, "direction": "incoming"}),
    );
    assert_eq!(refs["references"][0]["kind"], "calls");
    assert_eq!(refs["references"][0]["source"]["name"], "caller");
    assert_eq!(refs["references"][0]["target"]["id"], *helper);
    assert_eq!(refs["references"][0]["lines"], json!([5]));

    let caller = &refs["references"][0]["source"]["id"];
    let refs = client.call(
        "references",
        json!({"symbol_id": caller, "direction": "outgoing"}),
    );
    assert_eq!(refs["references"][0]["target"]["id"], *helper);

    fs::write(
        repo.join("worker.py"),
        format!(
            "{}\n\ndef new_symbol():\n    return caller()\n",
            INITIAL.replace("return 1", "return 2")
        ),
    )
    .unwrap();
    let report = client.call(
        "blast_radius",
        json!({"base": "baseline", "depth": 1, "limit": 1}),
    );
    assert_eq!(report["base"], "baseline");
    assert_eq!(report["max_depth"], 1);
    assert_eq!(report["changed_symbols"].as_array().unwrap().len(), 1);
    assert!(report["omitted"]["changed_symbols"].as_u64().unwrap() >= 1);
    let next = &report["pagination"]["changed_symbols"]["next_offset"];
    assert_eq!(*next, 1);
    let report_next = client.call(
        "blast_radius",
        json!({"base": "baseline", "depth": 1, "limit": 1, "offset": next}),
    );
    assert_ne!(
        report["changed_symbols"][0],
        report_next["changed_symbols"][0]
    );
    let search = client.call("search_symbols", json!({"query": "new_symbol", "limit": 1}));
    assert_eq!(search["symbols"][0]["name"], "new_symbol");
    assert!(search["revision"].as_u64().unwrap() > refs["revision"].as_u64().unwrap());

    let first = client.call("references", json!({"symbol_id": caller, "limit": 1}));
    assert_eq!(first["total"], 2);
    assert_eq!(first["next_offset"], 1);
    let second = client.call(
        "references",
        json!({"symbol_id": caller, "limit": 1, "offset": first["next_offset"]}),
    );
    assert_ne!(first["references"][0], second["references"][0]);
    assert_eq!(first["revision"], second["revision"]);
    assert!(second["next_offset"].is_null());

    let invalid = client.request(
        "tools/call",
        json!({"name": "blast_radius", "arguments": {"depth": 0}}),
    );
    assert_eq!(invalid["result"]["isError"], true, "{invalid}");
    let wrong_repo = client.request(
        "tools/call",
        json!({"name": "search_symbols", "arguments": {"query": "helper", "repository": tmp.path()}}),
    );
    assert!(
        wrong_repo["error"].is_object() || wrong_repo["result"]["isError"] == true,
        "{wrong_repo}"
    );
    let search = client.call("search_symbols", json!({"query": "worker.py", "limit": 1}));
    assert_eq!(search["total"], 4);
    assert_eq!(search["symbols"].as_array().unwrap().len(), 1);
    let second = client.call(
        "search_symbols",
        json!({"query": "worker.py", "offset": search["next_offset"]}),
    );
    assert_eq!(second["symbols"].as_array().unwrap().len(), 3);
    assert!(
        second["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .all(|symbol| *symbol != search["symbols"][0])
    );
    assert!(second["next_offset"].is_null());
}

#[test]
fn path_only_registration_routes_each_tool_to_its_requested_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let a = repo(tmp.path());
    let b = tmp.path().join("second checkout");
    git(tmp.path(), &["clone", "-q", "mcp", "second checkout"]);
    fs::write(
        b.join("worker.py"),
        INITIAL.replace("caller", "second_caller"),
    )
    .unwrap();
    let nested = b.join("nested");
    fs::create_dir(&nested).unwrap();

    let binary = Path::new(env!("CARGO_BIN_EXE_leyline"));
    let path = std::env::join_paths(
        std::iter::once(binary.parent().unwrap().to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new("leyline");
    command.current_dir(tmp.path()).env("PATH", path);
    let mut client = Client::launch(command);
    let list = client.request("tools/list", json!({}));
    for tool in list["result"]["tools"].as_array().unwrap() {
        assert!(tool["inputSchema"]["properties"]["repository"].is_object());
    }

    let search = client.call("search_symbols", json!({"query":"helper","repository":a}));
    let id = &search["symbols"][0]["id"];
    for (target, expected) in [(&nested, "second_caller"), (&a, "caller")] {
        let refs = client.call(
            "references",
            json!({"symbol_id":id,"direction":"incoming","repository":target}),
        );
        assert_eq!(refs["references"][0]["source"]["name"], expected);
    }
    let report = client.call("blast_radius", json!({"repository":b}));
    assert!(!report["changed_symbols"].as_array().unwrap().is_empty());
    let report = client.call("blast_radius", json!({"repository":a}));
    assert!(report["changed_symbols"].as_array().unwrap().is_empty());

    let no_default = client.request(
        "tools/call",
        json!({"name":"search_symbols","arguments":{"query":"helper"}}),
    );
    assert_eq!(no_default["result"]["isError"], true);
    let search = client.call(
        "search_symbols",
        json!({"query":"second_caller","repository":nested}),
    );
    assert_eq!(search["total"], 1);
}

#[test]
fn cli_impact_uses_git_base_and_preserves_positional_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(tmp.path());
    fs::write(
        repo.join("worker.py"),
        INITIAL.replace("return 1", "return 2"),
    )
    .unwrap();
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_leyline"));
        cmd.current_dir(tmp.path()).arg("mcp");
        cmd
    };
    let snapshot = cli().arg("--json").output().unwrap();
    assert!(snapshot.status.success(), "{:?}", snapshot);
    let snapshot: Value = serde_json::from_slice(&snapshot.stdout).unwrap();
    assert_eq!(snapshot["repository"], "mcp");

    let impact = cli()
        .args([
            "--impact", "--base", "baseline", "--depth", "1", "--limit", "1", "--offset", "0",
        ])
        .output()
        .unwrap();
    assert!(impact.status.success(), "{:?}", impact);
    let impact: Value = serde_json::from_slice(&impact.stdout).unwrap();
    assert_eq!(impact["base"], "baseline");
    assert_eq!(impact["max_depth"], 1);
    assert!(!impact["direct_dependents"].as_array().unwrap().is_empty());
    assert_eq!(impact["pagination"]["direct_dependents"]["limit"], 1);

    let invalid = cli().args(["--impact", "--depth", "11"]).output().unwrap();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
}

#[test]
fn literal_search_and_self_references_survive_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = repo(tmp.path());
    fs::write(repo.join("Δ_test.py"), "def Δelta():\n    return Δelta()\n").unwrap();
    for _ in 0..2 {
        let mut client = Client::start(&repo);
        for query in ["Δel", "δ", "El", "::Δ", "_test.py", "Δ_test.py::Δelta"] {
            let page = client.call("search_symbols", json!({"query":query,"limit":1}));
            assert!(page["total"].as_u64().unwrap() > 0, "{query}");
            let end = client.call(
                "search_symbols",
                json!({"query":query,"offset":page["total"]}),
            );
            assert_eq!(end["total"], page["total"]);
            assert_eq!(end["symbols"], json!([]));
        }
        for query in ["\" OR *", "%_", "a\u{0000}b"] {
            assert_eq!(
                client.call("search_symbols", json!({"query":query}))["total"],
                0
            );
        }
        let refs = client.call(
            "references",
            json!({"symbol_id":"Δ_test.py::Δelta","direction":"both"}),
        );
        assert_eq!(refs["total"], 1);
        assert_eq!(refs["references"][0]["lines"], json!([2]));
    }
}

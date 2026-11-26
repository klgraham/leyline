use rusqlite::Connection;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn command(repo: &Path, cache: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_leyline"));
    cmd.arg(repo).arg("--json").env("LEYLINE_CACHE_DIR", cache);
    cmd
}

fn snapshot(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn processes_share_a_snapshot_and_retry_an_interrupted_refresh() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cache = tmp.path().join("cache");
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    let file = repo.join("example.py");
    fs::write(&file, "def before(): pass\n").unwrap();

    let readers: Vec<_> = (0..4)
        .map(|_| {
            command(&repo, &cache)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut results = readers
        .into_iter()
        .map(|p| snapshot(p.wait_with_output().unwrap()));
    let first = results.next().unwrap();
    assert!(results.all(|v| v == first));

    let index = fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "sqlite3"))
        .unwrap();
    let db = Connection::open(index).unwrap();
    db.execute_batch("CREATE TRIGGER interrupt BEFORE INSERT ON symbols BEGIN SELECT RAISE(ABORT,'simulated write failure'); END;").unwrap();
    // A fresh process can serve the published revision while graph writes are disabled.
    assert_eq!(snapshot(command(&repo, &cache).output().unwrap()), first);
    fs::write(file, "def after(): pass\n").unwrap();
    let failed = command(&repo, &cache).output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("simulated write failure"));
    let prior: i64 = db
        .query_row(
            "SELECT count(*) FROM symbols WHERE id='example.py::before'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(prior, 1);
    assert_eq!(
        db.query_row("SELECT revision FROM publication", [], |r| r
            .get::<_, u64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("DROP TRIGGER interrupt").unwrap();
    let next = snapshot(command(&repo, &cache).output().unwrap());
    assert_eq!(next["revision"], 2);
    assert_eq!(next["symbols"][1]["id"], "example.py::after");
    assert_eq!(
        next["changes"]["modified"],
        serde_json::json!(["example.py"])
    );
}

#[test]
fn go_body_edits_match_a_fresh_index_including_edge_order() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cache = tmp.path().join("cache");
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(repo.join("lib")).unwrap();
    fs::write(repo.join("go.mod"), "module test.local/m\n").unwrap();
    fs::write(
        repo.join("lib/lib.go"),
        "package lib\nfunc A() {}\nfunc B() {}\n",
    )
    .unwrap();
    fs::write(
        repo.join("main.go"),
        "package main\nimport \"test.local/m/lib\"\nfunc call() { lib.A() }\n",
    )
    .unwrap();
    snapshot(command(&repo, &cache).output().unwrap());
    fs::write(
        repo.join("main.go"),
        "package main\nimport \"test.local/m/lib\"\nfunc call() {\n lib.B()\n call()\n}\n",
    )
    .unwrap();
    let updated = snapshot(command(&repo, &cache).output().unwrap());
    let fresh = snapshot(command(&repo, &tmp.path().join("fresh")).output().unwrap());
    for field in ["nodes", "symbols", "edges", "symbol_edges"] {
        assert_eq!(updated[field], fresh[field], "{field}");
    }
    assert_eq!(updated["revision"], 2);
}

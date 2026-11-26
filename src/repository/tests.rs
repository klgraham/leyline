use super::*;
use std::process::Command;

#[test]
fn symbol_checkpoint_survives_interruption_and_preserves_search_results() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("fixture");
    assert!(
        Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&root)
            .status()?
            .success()
    );
    fs::write(root.join("go.mod"), "module fixture\n")?;
    fs::write(
        root.join("main.go"),
        "package main\nfunc Alpha() {}\nfunc Beta() { Alpha() }\n",
    )?;
    fs::write(root.join("helper.py"), "def alpha(): pass\n")?;
    fs::write(
        root.join("main.rs"),
        "pub fn outer(){ fn nested() {} nested(); }",
    )?;
    fs::write(
        root.join("main.js"),
        "function jsHelper() {}
function jsCall() { jsHelper(); }",
    )?;
    fs::write(
        root.join("main.zig"),
        "fn helper() void {}
fn caller() void { helper(); }",
    )?;
    let path = tmp.path().join("index.sqlite3");
    let open = || -> io::Result<Repository> {
        let mut repository = Repository::open(&root, &[])?;
        repository.index_path = path.clone();
        Ok(repository)
    };
    let mut builder = open()?;
    let reader = open()?;
    let db = storage::writer(&path)?;
    db.execute_batch(
        "CREATE TRIGGER interrupt BEFORE UPDATE OF revision ON publication
        WHEN old.revision=0 BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
    )?;

    let (send, recv) = std::sync::mpsc::channel();
    let error = builder
        .scan_background(&|snapshot| send.send(snapshot).unwrap())
        .unwrap_err();
    assert!(error.to_string().contains("interrupted"));
    let symbols = recv.try_recv()?;
    assert_eq!(symbols.revision, 1);
    assert!(!reader.has_published_graph());
    assert!(symbols.matches_worktree(&reader.root)?);
    let query = |snapshot: &Snapshot, indexed| {
        storage::search_page(&snapshot.db(), &["alpha"], 1, 1, indexed)
    };
    let early = query(&symbols, false)?;
    assert_eq!(early.0, 2);
    assert_eq!(early.1.len(), 1);

    db.execute_batch("DROP TRIGGER interrupt")?;
    let mut restarted = open()?;
    let (send, recv) = std::sync::mpsc::channel();
    restarted.scan_background(&|snapshot| send.send(snapshot.revision).unwrap())?;
    assert_eq!(recv.try_recv()?, 1);
    assert!(restarted.has_published_graph());
    assert_eq!(restarted.revision(), 1);
    assert_eq!(early, query(&restarted.snapshot(), true)?);
    assert!(
        restarted
            .graph()
            .symbol_edges
            .iter()
            .any(|edge| edge["source"] == "main.go::Beta" && edge["target"] == "main.go::Alpha")
    );
    let mut one_pass = open()?;
    one_pass.index_path = tmp.path().join("one-pass.sqlite3");
    one_pass.scan()?;
    assert_eq!(
        serde_json::to_value(restarted.graph())?,
        serde_json::to_value(one_pass.graph())?
    );
    assert!(
        one_pass
            .graph()
            .symbols
            .iter()
            .any(|s| s["name"] == "nested")
    );
    fs::write(root.join("new.py"), "class Added: pass\n")?;
    assert!(!symbols.matches_worktree(&reader.root)?);
    restarted.scan()?;
    assert_eq!(restarted.revision(), 2);
    Ok(())
}

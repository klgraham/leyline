use std::fs;
use std::path::Path;
use std::process::Command;

use leyline::{Repository, impact};
use serde_json::Value;
use tempfile::TempDir;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn repository() -> TempDir {
    let temp = TempDir::new().unwrap();
    git(temp.path(), &["init", "-q"]);
    git(
        temp.path(),
        &["config", "user.email", "fixture@example.com"],
    );
    git(temp.path(), &["config", "user.name", "Fixture"]);
    temp
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", message]);
}

fn write(root: &Path, path: &str, source: &str) {
    fs::write(root.join(path), source).unwrap();
}

fn results(report: &Value, list: &str) -> Vec<Value> {
    report[list].as_array().unwrap().clone()
}

#[test]
fn traces_both_snapshots_without_attributing_unrelated_siblings() {
    let temp = repository();
    let root = temp.path();
    write(
        root,
        "api.py",
        "def changed():\n    return 1\n\ndef untouched():\n    return 2\n\ndef deleted():\n    return 3\n",
    );
    write(
        root,
        "client.py",
        "from api import changed, untouched, deleted\n\n\ndef first():\n    return changed() + last()\n\ndef last():\n    return first()\n\ndef unrelated():\n    return untouched()\n\ndef old_client():\n    return deleted()\n",
    );
    commit(root, "base");

    write(
        root,
        "api.py",
        "def changed():\n    return 99\n\ndef untouched():\n    return 2\n",
    );
    git(root, &["add", "api.py"]);
    write(
        root,
        "launch.py",
        "from client import last\n\ndef launch():\n    return last()\n",
    );
    let mut repository = Repository::open(root, &[]).unwrap();

    let report = impact::analyze(&mut repository, "HEAD", 3).unwrap();
    let changed = results(&report, "changed_symbols");
    assert_eq!(changed.len(), 3, "{changed:#?}");
    assert!(
        changed.iter().any(
            |entry| entry["before"]["name"] == "changed" && entry["after"]["name"] == "changed"
        )
    );
    assert!(
        changed
            .iter()
            .any(|entry| entry["before"]["name"] == "deleted" && entry["after"].is_null())
    );
    assert!(
        changed
            .iter()
            .any(|entry| entry["before"].is_null() && entry["after"]["name"] == "launch")
    );
    let direct = results(&report, "direct_dependents");
    assert_eq!(direct.len(), 5, "{direct:#?}");
    assert!(
        direct
            .iter()
            .any(|entry| entry["snapshot"] == "base" && entry["symbol"]["name"] == "old_client")
    );
    let first_edge = &direct
        .iter()
        .find(|entry| entry["snapshot"] == "worktree" && entry["symbol"]["name"] == "first")
        .unwrap()["witness"][0];
    assert_eq!(first_edge["source_file"], "client.py");
    assert_eq!(first_edge["kind"], "calls");
    assert_eq!(first_edge["lines"], serde_json::json!([5]));
    let transitive = results(&report, "transitive_dependents")
        .into_iter()
        .filter(|entry| entry["symbol"]["kind"] == "function")
        .collect::<Vec<_>>();
    assert_eq!(transitive.len(), 2, "{transitive:#?}");
    assert!(
        transitive
            .iter()
            .all(|entry| entry["symbol"]["name"] == "last" && entry["distance"] == 2)
    );
    assert!(
        transitive
            .iter()
            .all(|entry| entry["witness"][0]["target"] == entry["witness"][1]["source"])
    );
    let file_dependents = results(&report, "file_dependents");
    assert!(
        file_dependents
            .iter()
            .any(|entry| entry["file"] == "client.py"
                && entry["witness"][0]["lines"] == serde_json::json!([1]))
    );

    let shallow = impact::analyze(&mut repository, "HEAD", 1).unwrap();
    assert!(results(&shallow, "transitive_dependents").is_empty());
    assert!(
        results(&shallow, "uncertainties")
            .iter()
            .any(|entry| entry["kind"] == "depth_limit" && entry["scope"] == "symbols")
    );
    assert_eq!(report, impact::analyze(&mut repository, "HEAD", 3).unwrap());

    write(
        root,
        "api.py",
        "def changed():\n    return 99\n\ndef untouched():\n    return 33\n",
    );
    let refreshed = impact::analyze(&mut repository, "HEAD", 3).unwrap();
    assert!(
        results(&refreshed, "direct_dependents")
            .iter()
            .any(|entry| {
                entry["snapshot"] == "worktree" && entry["symbol"]["name"] == "unrelated"
            })
    );
}

#[test]
fn finds_staged_and_committed_moves_at_explicit_base() {
    let temp = repository();
    let root = temp.path();
    let body = "def moved():\n    x = 1\n    y = 2\n    z = 3\n    return x + y + z\n";
    write(root, "original.py", body);
    write(
        root,
        "client.py",
        "from original import moved\n\ndef client():\n    return moved()\n",
    );
    commit(root, "base");
    git(root, &["tag", "baseline"]);

    // Git detects this edited move from the staged blobs. The working tree has
    // an additional edit, and its callers should resolve against the new path.
    git(root, &["mv", "original.py", "new.py"]);
    write(root, "new.py", &body.replace("x = 1", "x = 8"));
    git(root, &["add", "new.py"]);
    write(root, "new.py", &body.replace("x = 1", "x = 9"));
    write(
        root,
        "client.py",
        "from new import moved\n\ndef client():\n    return moved()\n",
    );
    let mut repository = Repository::open(root, &[]).unwrap();
    let staged = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    let files = results(&staged, "changed_files");
    assert!(files.iter().any(|entry| entry["status"] == "renamed"
        && entry["before"] == "original.py"
        && entry["after"] == "new.py"));
    assert!(
        results(&staged, "changed_symbols")
            .iter()
            .any(|entry| entry["status"] == "moved"
                && entry["before"]["name"] == "moved"
                && entry["after"]["name"] == "moved")
    );

    commit(root, "renamed");
    let committed = impact::analyze(&mut repository, "baseline", 2).unwrap();
    assert_eq!(staged["changed_files"], committed["changed_files"]);
    assert!(
        results(
            &impact::analyze(&mut repository, "HEAD", 2).unwrap(),
            "changed_files"
        )
        .is_empty()
    );

    fs::rename(root.join("new.py"), root.join("unstaged.py")).unwrap();
    let unstaged = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(
        results(&unstaged, "changed_files")
            .iter()
            .any(|entry| entry["status"] == "renamed" && entry["after"] == "unstaged.py")
    );
    assert_eq!(
        impact::analyze(&mut repository, "--all", 1)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}

#[test]
fn clean_crlf_checkout_reuses_index_contents() {
    for attrs in [false, true] {
        let temp = repository();
        let root = temp.path();
        if attrs {
            write(
                root,
                ".gitattributes",
                "*.py text eol=crlf\n*.txt text eol=crlf\n",
            );
        } else {
            git(root, &["config", "core.autocrlf", "true"]);
        }
        write(root, "code.py", "def clean():\r\n    return 1\r\n");
        write(root, "notes.txt", "hello\r\nworld\r\n");
        commit(root, "base");
        assert_eq!(
            fs::read(root.join("code.py")).unwrap(),
            b"def clean():\r\n    return 1\r\n"
        );
        let mut repository = Repository::open(root, &[]).unwrap();
        assert!(
            results(
                &impact::analyze(&mut repository, "HEAD", 2).unwrap(),
                "changed_files"
            )
            .is_empty()
        );
        // Replace each path with the same bytes on a fresh inode, forcing raw comparison.
        for path in ["code.py", "notes.txt"] {
            let original = root.join(path);
            let backup = root.join("original.tmp");
            fs::rename(&original, &backup).unwrap();
            fs::copy(&backup, &original).unwrap();
            fs::remove_file(&backup).unwrap();
        }
        let touched = impact::analyze(&mut repository, "HEAD", 2).unwrap();
        assert!(
            results(&touched, "changed_files").is_empty(),
            "{touched:#?}"
        );
    }
}

#[test]
fn reports_unsupported_files_and_parse_errors() {
    let temp = repository();
    let root = temp.path();
    write(root, "api.py", "def clean():\n    return 1\n");
    commit(root, "base");
    write(root, "api.py", "def broken(:\n");
    write(root, "app.yaml", "name: app\n");
    let mut repository = Repository::open(root, &[]).unwrap();
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    let unknown = results(&report, "uncertainties");
    assert!(
        unknown
            .iter()
            .any(|entry| entry["kind"] == "unsupported_file" && entry["after"] == "app.yaml")
    );
    assert!(unknown.iter().any(|entry| entry["kind"] == "parse_error"
        && entry["snapshot"] == "worktree"
        && entry["file"] == "api.py"));
    fs::remove_file(root.join("app.yaml")).unwrap();
    let refreshed = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(
        results(&refreshed, "changed_files")
            .iter()
            .all(|entry| entry["after"] != "app.yaml")
    );
}

#[cfg(unix)]
#[test]
fn impact_does_not_run_repository_filters_or_fsmonitor() {
    let temp = repository();
    let root = temp.path();
    write(root, "code.py", "def clean():\n    return 1\n");
    let source = "def movable():\n    x = 1\n    y = 2\n    z = 3\n    return x + y + z\n";
    write(root, "move.py", source);
    write(root, ".gitattributes", "*.py filter=marker diff=marker\n");
    commit(root, "base");
    git(root, &["mv", "move.py", "moved.py"]);
    write(root, "moved.py", &source.replace("x = 1", "x = 8"));
    git(root, &["add", "moved.py"]);
    let script = root.join("marker.sh");
    write(root, "marker.sh", "#!/bin/sh\ntouch ran-marker\ncat\n");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(root, &["config", "core.fsmonitor", "./marker.sh"]);
    git(root, &["config", "filter.marker.clean", "./marker.sh"]);
    git(root, &["config", "diff.marker.textconv", "./marker.sh"]);
    write(root, "code.py", "def clean():\n    return 2\n");
    let mut repository = Repository::open(root, &[]).unwrap();
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(
        results(&report, "changed_files")
            .iter()
            .any(|entry| entry["after"] == "code.py")
    );
    assert!(
        results(&report, "changed_files")
            .iter()
            .any(|entry| entry["status"] == "renamed" && entry["after"] == "moved.py")
    );
    assert!(!root.join("ran-marker").exists());
}

#[test]
fn compares_staged_gitlink_pointers_without_entering_submodules() {
    let temp = repository();
    let root = temp.path();
    write(root, "note.txt", "first\n");
    commit(root, "first");
    let initial = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let initial = String::from_utf8(initial.stdout).unwrap();
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},nested", initial.trim()),
        ],
    );
    git(root, &["commit", "-qm", "base gitlink"]);
    let next = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let next = String::from_utf8(next.stdout).unwrap();
    let mut repository = Repository::open(root, &[]).unwrap();
    let clean = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(results(&clean, "changed_files").is_empty());

    git(
        root,
        &[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},nested", next.trim()),
        ],
    );
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(
        results(&report, "changed_files")
            .iter()
            .any(|entry| { entry["status"] == "modified" && entry["after"] == "nested" })
    );
    assert!(
        results(&report, "uncertainties")
            .iter()
            .any(|entry| entry["kind"] == "submodules")
    );
}

#[test]
fn pages_large_result_sets_without_skipping_witnesses() {
    let temp = repository();
    let root = temp.path();
    let mut code = String::from("def target():\n    return 1\n\n");
    for number in 0..260 {
        code.push_str(&format!(
            "def caller_{number:03}():\n    return target()\n\n"
        ));
    }
    write(root, "code.py", &code);
    commit(root, "base");
    write(root, "code.py", &code.replacen("return 1", "return 2", 1));

    let mut repository = Repository::open(root, &[]).unwrap();
    let mut deduplicated = std::collections::BTreeSet::new();
    for (offset, length, next) in [(0, 200, Some(200)), (200, 200, Some(400)), (400, 120, None)] {
        let report = impact::analyze_page(&mut repository, "HEAD", 1, offset, 200).unwrap();
        let rows = results(&report, "direct_dependents");
        assert_eq!(rows.len(), length);
        let metadata = &report["pagination"]["direct_dependents"];
        assert_eq!(metadata["total"], 520);
        assert_eq!(metadata["next_offset"], serde_json::json!(next));
        for row in rows {
            let identity = (
                row["snapshot"].as_str().unwrap().to_owned(),
                row["symbol"]["id"].as_str().unwrap().to_owned(),
            );
            assert!(deduplicated.insert(identity));
            assert_eq!(row["witness"][0]["target"], "code.py::target");
        }
    }
    assert_eq!(deduplicated.len(), 520);
}

#[cfg(unix)]
#[test]
fn a_clean_filter_cannot_hide_working_source_changes() {
    let temp = repository();
    let root = temp.path();
    write(root, "code.py", "def target():\n    return 1\n");
    write(
        root,
        "caller.py",
        "from code import target\n\ndef call():\n    return target()\n",
    );
    write(root, ".gitattributes", "code.py filter=fixture\n");
    commit(root, "base");
    write(
        root,
        "filter.sh",
        "#!/bin/sh\ntouch filter-ran\nprintf 'def target():\\n    return 1\\n'\n",
    );
    git(root, &["config", "filter.fixture.clean", "sh ./filter.sh"]);
    write(root, "code.py", "def target():\n    return 2\n");
    git(root, &["add", "code.py"]);
    assert!(root.join("filter-ran").exists());
    fs::remove_file(root.join("filter-ran")).unwrap();
    git(
        root,
        &["diff", "--cached", "--quiet", "HEAD", "--", "code.py"],
    );

    let mut repository = Repository::open(root, &[]).unwrap();
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(
        results(&report, "changed_symbols")
            .iter()
            .any(|entry| entry["after"]["name"] == "target")
    );
    assert!(
        results(&report, "direct_dependents")
            .iter()
            .any(|entry| entry["symbol"]["name"] == "call")
    );
    assert!(
        results(&report, "uncertainties")
            .iter()
            .any(|entry| entry["kind"] == "git_content_transforms")
    );
    assert!(!root.join("filter-ran").exists());
}

#[test]
fn traces_go_manifest_resolution_changes_through_unchanged_callers() {
    let temp = repository();
    let root = temp.path();
    let manifest = "module fixture.test/main\n\nrequire fixture.test/dep v1.0.0\nreplace fixture.test/dep => ./first\n";
    write(root, "go.mod", manifest);
    write(
        root,
        "main.go",
        "package main\n\nimport \"fixture.test/dep\"\n\nfunc owner() { dep.Run() }\nfunc caller() { owner() }\nfunc local() {}\nfunc unrelated() { local() }\n",
    );
    for directory in ["first", "second"] {
        fs::create_dir(root.join(directory)).unwrap();
        write(
            root,
            &format!("{directory}/go.mod"),
            "module fixture.test/dep\n",
        );
        write(
            root,
            &format!("{directory}/dep.go"),
            "package dep\n\nfunc Run() {}\n",
        );
    }
    commit(root, "base");
    write(root, "go.mod", &manifest.replace("./first", "./second"));

    let mut repository = Repository::open(root, &[]).unwrap();
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(results(&report, "changed_symbols").is_empty());
    assert_eq!(report["changed_files"][0]["after"], "go.mod");
    assert_eq!(report["changed_files"][0]["worktree_ranges"][0]["start"], 4);
    let resolutions = results(&report, "resolution_changes");
    let owner = resolutions
        .iter()
        .find(|entry| entry["owner"]["name"] == "owner")
        .unwrap_or_else(|| panic!("{report:#?}"));
    assert_eq!(owner["kind"], "calls");
    assert_eq!(owner["line"], 5);
    assert_eq!(owner["before"][0]["file"], "first/dep.go");
    assert_eq!(owner["after"][0]["file"], "second/dep.go");
    assert!(
        resolutions
            .iter()
            .all(|entry| entry["owner"]["name"] != "unrelated")
    );

    let direct = results(&report, "direct_dependents");
    assert_eq!(direct.len(), 2, "{direct:#?}");
    assert!(
        direct
            .iter()
            .all(|entry| entry["symbol"]["name"] == "caller"
                && entry["witness"][0]["lines"] == serde_json::json!([6]))
    );
}

#[cfg(unix)]
#[test]
fn directory_symlinks_do_not_reuse_old_entry_metadata() {
    let temp = repository();
    let root = temp.path();
    fs::create_dir(root.join("old")).unwrap();
    write(root, "old/code.py", "def target():\n    return 1\n");
    commit(root, "base");

    let mut repository = Repository::open(root, &[]).unwrap();
    assert!(
        results(
            &impact::analyze(&mut repository, "HEAD", 2).unwrap(),
            "changed_files"
        )
        .is_empty()
    );
    fs::rename(root.join("old"), root.join("new")).unwrap();
    std::os::unix::fs::symlink("new", root.join("old")).unwrap();
    let report = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(results(&report, "changed_files").iter().any(|entry| {
        entry["status"] == "renamed"
            && entry["before"] == "old/code.py"
            && entry["after"] == "new/code.py"
    }));
}

#[test]
fn clean_and_unsupported_only_requests_do_not_build_source_graphs() {
    let temp = repository();
    let root = temp.path();
    write(root, "code.py", "def target():\n    return 1\n");
    commit(root, "base");

    let mut repository = Repository::open(root, &[]).unwrap();
    let clean = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert!(results(&clean, "changed_files").is_empty());
    assert!(repository.graph().nodes.is_empty());

    write(root, "configuration.json", "{}\n");
    let unsupported = impact::analyze(&mut repository, "HEAD", 2).unwrap();
    assert_eq!(
        unsupported["changed_files"][0]["after"],
        "configuration.json"
    );
    assert!(repository.graph().nodes.is_empty());
    assert!(repository.scan().unwrap());
    assert!(
        repository
            .graph()
            .symbols
            .iter()
            .any(|symbol| symbol["name"] == "target")
    );
}

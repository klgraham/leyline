use std::fs;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn new_repo(files: &[(&str, &str)]) -> TempDir {
    let repo = TempDir::new().unwrap();
    let output = Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    for (name, contents) in files {
        let path = repo.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    repo
}

fn scan(files: &[(&str, &str)]) -> Value {
    let repo = new_repo(files);
    let output = Command::new(env!("CARGO_BIN_EXE_leyline"))
        .arg("--json")
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (file, _) in files {
        if file.ends_with(".mod") || file.contains("broken.") {
            continue;
        }
        let node = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == *file)
            .unwrap_or_else(|| panic!("missing {file}"));
        assert!(node["parse_error"].is_null(), "{file}: {node}");
    }
    graph
}

fn calls(graph: &Value, source: &str) -> Vec<(String, Vec<u64>)> {
    let mut result = graph["symbol_edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["source"] == source && edge["kind"] == "calls")
        .map(|edge| {
            (
                edge["target"].as_str().unwrap().to_owned(),
                edge["lines"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n.as_u64().unwrap())
                    .collect(),
            )
        })
        .collect::<Vec<_>>();
    result.sort();
    result
}

fn assert_relation(graph: &Value, source: &str, target: &str, kind: &str) {
    assert!(
        graph["symbol_edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| {
                edge["source"] == source && edge["target"] == target && edge["kind"] == kind
            }),
        "missing {kind} edge from {source} to {target}"
    );
}

fn assert_symbol(graph: &Value, id: &str, kind: &str, parent: &str) {
    let symbol = graph["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["id"] == id)
        .unwrap_or_else(|| panic!("missing {id}"));
    assert_eq!(symbol["kind"], kind);
    assert_eq!(symbol["parent"], parent);
    assert!(symbol["line"].as_u64() <= symbol["end_line"].as_u64());
}

#[test]
fn indexes_ruby_and_typescript_declarations_through_the_cli() {
    let graph = scan(&[
        (
            "lib/service.rb",
            "module Services\n  class Client\n    LIMIT = 10\n    def build(value) = value\n    def self.build(value) = new\n    class << self\n      def default; end\n    end\n    alias :make :build\n  end\nend\nclass Services::Worker; end\n",
        ),
        ("tools.prod/Rakefile", "def prepare; end\n"),
        ("package.gemspec", "VERSION = '1.0'\n"),
        (
            "api.d.ts",
            "declare namespace API {\n  export interface Request { id: string; send(): void }\n  export type Identifier = string | number;\n  export function fetch(id: Identifier): Request;\n}\n",
        ),
        (
            "service.mts",
            "export abstract class Service {\n  #count = 0;\n  abstract run(): void;\n}\nexport enum State { Pending, Done = 2 }\n",
        ),
        ("version.cts", "const version: number = 1;\n"),
        (
            "View.tsx",
            "export const View = (props: { title: string }) => <h1>{props.title}</h1>;\n",
        ),
    ]);
    for (file, name, kind, parent) in [
        ("lib/service.rb", "Services", "module", ""),
        ("lib/service.rb", "Services.Client", "class", "Services"),
        (
            "lib/service.rb",
            "Services.Client.LIMIT",
            "constant",
            "Services.Client",
        ),
        (
            "lib/service.rb",
            "Services.Client.build",
            "method",
            "Services.Client",
        ),
        (
            "lib/service.rb",
            "Services.Client.self.build",
            "method",
            "Services.Client",
        ),
        (
            "lib/service.rb",
            "Services.Client.self.default",
            "method",
            "Services.Client",
        ),
        (
            "lib/service.rb",
            "Services.Client.make",
            "method",
            "Services.Client",
        ),
        ("lib/service.rb", "Services::Worker", "class", ""),
        ("tools.prod/Rakefile", "prepare", "method", ""),
        ("package.gemspec", "VERSION", "constant", ""),
        ("api.d.ts", "API", "namespace", ""),
        ("api.d.ts", "API.Request", "interface", "API"),
        ("api.d.ts", "API.Request.id", "field", "API.Request"),
        ("api.d.ts", "API.Request.send", "method", "API.Request"),
        ("api.d.ts", "API.Identifier", "type", "API"),
        ("api.d.ts", "API.fetch", "function", "API"),
        ("service.mts", "Service.#count", "field", "Service"),
        ("service.mts", "Service.run", "method", "Service"),
        ("service.mts", "State.Pending", "variant", "State"),
        ("service.mts", "State.Done", "variant", "State"),
        ("version.cts", "version", "variable", ""),
        ("View.tsx", "View", "function", ""),
    ] {
        let parent = if parent.is_empty() {
            file.to_owned()
        } else {
            format!("{file}::{parent}")
        };
        assert_symbol(&graph, &format!("{file}::{name}"), kind, &parent);
    }
    let method = graph["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["id"] == "lib/service.rb::Services.Client.build")
        .unwrap();
    assert_eq!(method["line"], 4);
    assert_eq!(method["signature"], "def build(value)");
    assert_eq!(graph["edges"], serde_json::json!([]));
    assert_eq!(graph["symbol_edges"], serde_json::json!([]));
}

#[test]
fn typescript_and_tsx_cache_facts_by_grammar() {
    let source = "const value = <number>1;\n";
    let graph = scan(&[("plain.ts", source), ("broken.tsx", source)]);
    assert_symbol(&graph, "plain.ts::value", "variable", "plain.ts");
    let broken = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "broken.tsx")
        .unwrap();
    assert!(broken["parse_error"].is_string());
    assert_eq!(broken["definitions"], serde_json::json!([]));
}

#[test]
fn initialized_variables_link_a_side_effect_import_to_its_provider() {
    let graph = scan(&[
        ("go.mod", "module example.test/project\n"),
        (
            "main.go",
            "package main\nimport _ \"example.test/project/hooks\"\n",
        ),
        (
            "hooks/initialize.go",
            "package hooks\nvar registered = install()\n",
        ),
        (
            "hooks/register.go",
            "package hooks\nfunc install() bool { return true }\n",
        ),
    ]);
    assert_relation(&graph, "main.go", "hooks/initialize.go", "imports");
    assert_relation(
        &graph,
        "hooks/initialize.go",
        "hooks/register.go::install",
        "calls",
    );
}

#[test]
fn excessive_syntax_nesting_is_reported_per_file() {
    let source = format!(
        "package p\nfunc f() int {{ return {}1 }}\n",
        "1+".repeat(300)
    );
    let graph = scan(&[
        ("deep.go", &source),
        (
            "broken.rs",
            &format!("fn deep() -> i32 {{ {}1 }}", "1+".repeat(300)),
        ),
        ("valid.go", "package p\nfunc g() {}\n"),
    ]);
    let diagnostic = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "broken.rs")
        .unwrap()["parse_error"]
        .as_str()
        .unwrap();
    assert!(diagnostic.contains("nesting"));
    assert_symbol(&graph, "valid.go::g", "function", "valid.go");
}

#[test]
fn go_new_accepts_expressions_alongside_types() {
    let graph = scan(&[
        (
            "valid.go",
            "package p\nfunc score() int { return 1 }\nfunc f() {\n _ = new([]int)\n _ = new(score())\n _ = new(1 + 2)\n _ = new(\"new(\")\n}\n",
        ),
        ("broken.go", "package p\nfunc f() { _ = new(1+) }\n"),
    ]);
    assert_eq!(
        calls(&graph, "valid.go::f"),
        vec![("valid.go::score".into(), vec![5])]
    );
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "broken.go" && node["parse_error"].is_string())
    );
}

#[test]
fn rust_calls_follow_module_declarations_and_use_paths() {
    let graph = scan(&[
        (
            "src/lib.rs",
            concat!(
                "mod helpers;\n",
                "mod collision;\n",
                "use crate::helpers::{self as tools, run as invoke, Worker};\n",
                "use crate::collision::run as ambiguous;\n",
                "pub fn current(x: Worker) {\n",
                "    invoke();\n",
                "    tools::run();\n",
                "    tools::Worker::new();\n",
                "    { let invoke = || (); invoke(); }\n",
                "    ambiguous();\n",
                "    external::run();\n",
                "}\n",
                "pub fn shadow((invoke, tools): (fn(), Worker)) { invoke(); tools.run(); }\n",
                "fn scoped() { orphan(); }\n",
            ),
        ),
        (
            "src/helpers/mod.rs",
            concat!(
                "mod nested;\n",
                "pub fn run() { nested::finish(); }\n",
                "pub struct Worker;\n",
                "impl Worker { pub fn new() -> Self { Worker } }\n",
                "pub trait Work { fn handle(&self); }\n",
            ),
        ),
        (
            "src/helpers/nested.rs",
            "pub fn finish() { super::run(); }\n",
        ),
        ("src/unrelated.rs", "fn run() {}\nfn orphan() {}\n"),
        ("src/collision.rs", "pub fn run() {}\n"),
        ("src/collision/mod.rs", "pub fn run() {}\n"),
    ]);
    assert_eq!(
        calls(&graph, "src/lib.rs::current"),
        vec![
            ("src/helpers/mod.rs::Worker.new".to_owned(), vec![8]),
            ("src/helpers/mod.rs::run".to_owned(), vec![6, 7]),
        ]
    );
    assert_eq!(
        calls(&graph, "src/helpers/mod.rs::run"),
        vec![("src/helpers/nested.rs::finish".to_owned(), vec![2]),]
    );
    assert_eq!(
        calls(&graph, "src/helpers/nested.rs::finish"),
        vec![("src/helpers/mod.rs::run".to_owned(), vec![1]),]
    );
    assert!(calls(&graph, "src/lib.rs::shadow").is_empty());
    assert!(calls(&graph, "src/lib.rs::scoped").is_empty());
    assert_symbol(
        &graph,
        "src/helpers/mod.rs::Worker",
        "struct",
        "src/helpers/mod.rs",
    );
    assert_symbol(
        &graph,
        "src/helpers/mod.rs::Worker.new",
        "method",
        "src/helpers/mod.rs::Worker",
    );
    assert_symbol(
        &graph,
        "src/helpers/mod.rs::Work.handle",
        "method",
        "src/helpers/mod.rs::Work",
    );
    assert_relation(
        &graph,
        "src/lib.rs::current",
        "src/helpers/mod.rs::Worker",
        "references",
    );
    assert_relation(&graph, "src/lib.rs", "src/helpers/mod.rs::run", "imports");
}

#[test]
fn go_calls_follow_same_package_and_local_module_imports() {
    let graph = scan(&[
        ("go.mod", "module example.com/demo\n"),
        (
            "main.go",
            concat!(
                "package main\n",
                "import (\n",
                "    \"example.com/demo/helpers\"\n",
                "    pkg \"example.com/demo/other\"\n",
                "    external \"other.example/demo/helpers\"\n",
                "    nested \"example.com/demo/nested\"\n",
                ")\n",
                "func run(x library.Item) {\n",
                "    shared()\n",
                "    library.Run()\n",
                "    pkg.Run()\n",
                "    library.private()\n",
                "    duplicate()\n",
                "    external.Run()\n",
                "    nested.Run()\n",
                "    { library := other(); library.Run() }\n",
                "    library.Run()\n",
                "    library.Ambiguous()\n",
                "}\n",
                "func shadow(shared func()) { shared() }\n",
            ),
        ),
        (
            "helper.go",
            "package main\nfunc shared() {}\nfunc duplicate() {}\n",
        ),
        ("duplicate.go", "package main\nfunc duplicate() {}\n"),
        (
            "helpers/a.go",
            concat!(
                "package library\n",
                "type Item struct {}\n",
                "func (i Item) Method() {}\n",
                "func Run() {}\n",
                "func Ambiguous() {}\n",
                "func private() {}\n",
            ),
        ),
        ("helpers/b.go", "package library\nfunc Ambiguous() {}\n"),
        ("other/lib.go", "package other\nfunc Run() {}\n"),
        ("nested/go.mod", "module example.com/nested\n"),
        ("nested/lib.go", "package nested\nfunc Run() {}\n"),
        ("elsewhere/same.go", "package main\nfunc shared() {}\n"),
    ]);
    assert_eq!(
        calls(&graph, "main.go::run"),
        vec![
            ("helper.go::shared".to_owned(), vec![9]),
            ("helpers/a.go::Run".to_owned(), vec![10, 17]),
            ("other/lib.go::Run".to_owned(), vec![11]),
        ]
    );
    assert!(calls(&graph, "main.go::shadow").is_empty());
    assert_symbol(
        &graph,
        "helpers/a.go::Item.Method",
        "method",
        "helpers/a.go::Item",
    );
    assert_relation(&graph, "main.go::run", "helpers/a.go::Item", "references");
    assert_relation(&graph, "main.go", "helpers/a.go", "imports");
    assert!(
        !graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "go.mod")
    );
}

#[test]
fn zig_calls_follow_file_imports_and_lexical_aliases() {
    let graph = scan(&[
        (
            "src/main.zig",
            concat!(
                "const util = @import(\"lib/tools.zig\");\n",
                "const runTool = util.run;\n",
                "pub fn run(item: util.Item) void {\n",
                "    util.run();\n",
                "    runTool();\n",
                "    @import(\"./lib/tools.zig\").run();\n",
                "    {\n",
                "        const util = @import(\"../other.zig\");\n",
                "        util.run();\n",
                "    }\n",
                "    util.run();\n",
                "    util.duplicate();\n",
                "    util.hidden();\n",
                "    item.run();\n",
                "    missing.run();\n",
                "    if (get()) |util| util.run();\n",
                "}\n",
                "fn shadow(util: Any) void { util.run(); }\n",
            ),
        ),
        (
            "src/lib/tools.zig",
            concat!(
                "pub const Item = struct {\n",
                "    pub fn run(self: Item) void {}\n",
                "};\n",
                "pub fn run() void { finish(); }\n",
                "fn finish() void {}\n",
                "fn hidden() void {}\n",
                "pub fn duplicate() void {}\n",
                "pub fn duplicate() void {}\n",
            ),
        ),
        ("other.zig", "pub fn run() void {}\n"),
        ("elsewhere/main.zig", "pub fn run() void {}\n"),
        ("broken.zig", "fn {\n"),
    ]);
    assert_eq!(
        calls(&graph, "src/main.zig::run"),
        vec![
            ("other.zig::run".to_owned(), vec![9]),
            ("src/lib/tools.zig::run".to_owned(), vec![4, 5, 6, 11]),
        ]
    );
    assert_eq!(
        calls(&graph, "src/lib/tools.zig::run"),
        vec![("src/lib/tools.zig::finish".to_owned(), vec![4]),]
    );
    assert!(calls(&graph, "src/main.zig::shadow").is_empty());
    assert_symbol(
        &graph,
        "src/lib/tools.zig::Item.run",
        "method",
        "src/lib/tools.zig::Item",
    );
    assert_relation(
        &graph,
        "src/main.zig::run",
        "src/lib/tools.zig::Item",
        "references",
    );
    assert_relation(&graph, "src/main.zig", "src/lib/tools.zig", "imports");
    assert_relation(&graph, "src/main.zig::run", "other.zig", "imports");
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| { node["id"] == "broken.zig" && node["parse_error"].is_string() })
    );
}

#[test]
fn go_replace_links_only_referenced_files_and_initializers() {
    let graph = scan(&[
        (
            "go.mod",
            concat!(
                "module example.com/app\n",
                "replace (\n",
                "    example.com/other => ./staging/other\n",
                "    example.com/another v1.2.3 => ./staging/other\n",
                ")\n",
            ),
        ),
        (
            "entry.go",
            concat!(
                "package app\n",
                "import (\n",
                "    \"example.com/other/api\"\n",
                "    alternative \"example.com/another/api\"\n",
                ")\n",
                "func handle() { api.Run(); alternative.Run() }\n",
            ),
        ),
        ("staging/other/go.mod", "module example.com/other\n"),
        ("staging/other/api/run.go", "package api\nfunc Run() {}\n"),
        (
            "staging/other/api/unreferenced.go",
            "package api\nfunc Other() {}\n",
        ),
        ("staging/other/api/init.go", "package api\nfunc init() {}\n"),
    ]);
    assert_eq!(
        calls(&graph, "entry.go::handle"),
        vec![("staging/other/api/run.go::Run".to_owned(), vec![6])]
    );
    let imports: Vec<_> = graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|edge| edge["importer"] == "entry.go")
        .map(|edge| (edge["dependency"].as_str().unwrap(), edge["lines"].clone()))
        .collect();
    assert_eq!(
        imports,
        vec![
            ("staging/other/api/init.go", serde_json::json!([3])),
            ("staging/other/api/run.go", serde_json::json!([3])),
        ]
    );
}

#[test]
fn zig_exported_alias_resolves_in_its_declaring_file() {
    let graph = scan(&[
        (
            "main.zig",
            "const sdk = @import(\"sdk/api.zig\");\npub fn run() void { sdk.run(); }\n",
        ),
        (
            "sdk/api.zig",
            "const implementation = @import(\"internal.zig\");\npub const run = implementation.run;\n",
        ),
        ("sdk/internal.zig", "pub fn run() void {}\n"),
        ("internal.zig", "pub fn run() void {}\n"),
    ]);
    assert_eq!(
        calls(&graph, "main.zig::run"),
        vec![("sdk/internal.zig::run".to_owned(), vec![2])]
    );
    assert_relation(&graph, "main.zig", "sdk/api.zig", "imports");
    assert_relation(&graph, "sdk/api.zig", "sdk/internal.zig", "imports");
}

#[test]
fn go_relinks_unchanged_sources_when_manifests_or_providers_change() {
    let directory = new_repo(&[
        ("go.mod", "module example.com/app\n"),
        (
            "main.go",
            "package app\nimport \"example.com/lib/api\"\nfunc handle() { api.Run() }\n",
        ),
        ("lib/go.mod", "module example.com/lib\n"),
        ("lib/api/run.go", "package api\nfunc Run() {}\n"),
    ]);
    let mut repo = leyline::Repository::open(directory.path(), &[]).unwrap();
    let mut scan = || {
        assert!(repo.scan().unwrap());
        let mut json = Vec::new();
        repo.write_json(&mut json).unwrap();
        serde_json::from_slice::<Value>(&json).unwrap()
    };
    assert!(calls(&scan(), "main.go::handle").is_empty());

    fs::write(
        directory.path().join("go.mod"),
        "module example.com/app\nreplace example.com/lib => ./lib\n",
    )
    .unwrap();
    let graph = scan();
    assert_eq!(graph["changes"]["modified"], serde_json::json!([]));
    let resolved = vec![("lib/api/run.go::Run".to_owned(), vec![3])];
    assert_eq!(calls(&graph, "main.go::handle"), resolved);

    let duplicate = directory.path().join("lib/api/duplicate.go");
    fs::write(&duplicate, "package api\nfunc Run() {}\n").unwrap();
    assert!(calls(&scan(), "main.go::handle").is_empty());
    fs::remove_file(duplicate).unwrap();
    assert_eq!(calls(&scan(), "main.go::handle"), resolved);
}

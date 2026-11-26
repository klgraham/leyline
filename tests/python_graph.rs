use std::collections::BTreeMap;
use std::fs;
use std::process::Command;

use leyline::Repository;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    repository: Repository,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        assert!(
            Command::new("git")
                .current_dir(root.path())
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let repository = Repository::open(root.path(), &[]).unwrap();
        let fixture = Self { root, repository };
        fixture.write("src/pkg/__init__.py", "from .model import Record\n");
        fixture.write(
            "src/pkg/model.py",
            r#"class Record:
    """A measurement from the sensor."""

    def read(self, *, scale: int = 1) -> int:
        return self.value * scale

def factory() -> Record:
    return Record()
"#,
        );
        fixture.write(
            "src/pkg/service.py",
            r#"from . import Record as Reading
import pkg.model as models

class Reader(Reading):
    def __init__(self, record: Reading):
        self.record = record

    async def run(self):
        return self.record.read()

def handle(x: "Reading"):
    def inner():
        return x.read()
    item = models.factory()
    item.read()
    return inner()

def ambiguous(Reading):
    return Reading()

def uncertain(choice):
    value = Reading()
    if choice:
        value = object()
    return value.read()

first = Reader(Reading()).read()
"#,
        );
        fixture
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn scan(&mut self) -> Value {
        assert!(self.repository.scan().unwrap());
        let mut snapshot = Vec::new();
        self.repository.write_json(&mut snapshot).unwrap();
        serde_json::from_slice(&snapshot).unwrap()
    }
}

fn edges(data: &Value) -> BTreeMap<(&str, &str, &str), &Value> {
    data["symbol_edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                (
                    row["source"].as_str().unwrap(),
                    row["target"].as_str().unwrap(),
                    row["kind"].as_str().unwrap(),
                ),
                &row["lines"],
            )
        })
        .collect()
}

#[test]
fn python_reference_ownership_and_documentation() {
    let data = Fixture::new().scan();
    let symbols: BTreeMap<_, _> = data["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|symbol| (symbol["id"].as_str().unwrap(), symbol))
        .collect();
    let edges = edges(&data);
    let model = "src/pkg/model.py::";
    let service = "src/pkg/service.py";
    assert_eq!(
        symbols[&*format!("{model}Record")]["summary"],
        "A measurement from the sensor."
    );
    let read = symbols[&*format!("{model}Record.read")];
    assert_eq!(read["parent"], format!("{model}Record"));
    assert_eq!(read["signature"], "def read(self, *, scale: int=1) -> int");
    assert!(
        read["summary"]
            .as_str()
            .unwrap()
            .contains("self.value * scale")
    );
    assert_eq!(
        symbols[&*format!("{service}::Reader.run")]["signature"],
        "async def run(self)"
    );
    for (suffix, target, kind) in [
        ("", "Record", "imports"),
        ("::Reader", "Record", "inherits"),
        ("::Reader.__init__", "Record", "annotates"),
        ("::Reader.run", "Record.read", "calls"),
        ("::handle", "Record", "annotates"),
        ("::handle", "factory", "calls"),
        ("::handle", "Record.read", "calls"),
        ("::handle.inner", "Record.read", "calls"),
        ("", "Record.read", "calls"),
        ("", "Record", "constructs"),
    ] {
        let src = format!("{service}{suffix}");
        let dst = format!("{model}{target}");
        assert!(
            edges.contains_key(&(src.as_str(), dst.as_str(), kind)),
            "missing {src} {kind} {dst}"
        );
    }
    assert_eq!(
        edges[&(
            "src/pkg/service.py::Reader.run",
            "src/pkg/model.py::Record.read",
            "calls"
        )],
        &json!([9])
    );
    assert!(
        !edges
            .keys()
            .any(|(source, _, _)| source.ends_with("::ambiguous"))
    );
    assert!(!edges.contains_key(&(
        "src/pkg/service.py::uncertain",
        "src/pkg/model.py::Record.read",
        "calls"
    )));
    assert!(
        edges
            .keys()
            .all(|(src, dst, _)| symbols.contains_key(src) && symbols.contains_key(dst))
    );
}

#[test]
fn python_inherited_calls_decorators_and_callbacks() {
    let mut fixture = Fixture::new();
    fixture.write(
        "src/pkg/views.py",
        r#"from .model import Record

def observe(fn): return fn

class View(Record):
    @observe
    def read(self):
        return super().read()

def collect(rows):
    callback = lambda item: observe(item)
    return [callback(row) for row in rows]
"#,
    );
    let data = fixture.scan();
    let edges = edges(&data);
    for expected in [
        (
            "src/pkg/views.py::View.read",
            "src/pkg/model.py::Record.read",
            "calls",
        ),
        (
            "src/pkg/views.py::View.read",
            "src/pkg/views.py::observe",
            "decorated by",
        ),
        (
            "src/pkg/views.py::collect",
            "src/pkg/views.py::observe",
            "calls",
        ),
    ] {
        assert!(edges.contains_key(&expected), "missing {expected:?}");
    }
}

#[test]
fn python_normalizes_identifiers_and_preserves_string_literals() {
    let mut fixture = Fixture::new();
    let path = "src/pkg/unicode.py";
    fixture.write(
        path,
        r#"from .ｍodel import Ｒecord as Ｉmported
import pkg.ｍodel as ｍodels

def ｆ(): pass
ℱ = f
F()
models.ｆactory()

class Keeper:
    def __init__(ｓelf):
        self.ｒecord = Imported()

    def ｒead(self):
        return self.record.ｒead()

def consumer(ｌabel="ℱ"):
    """Keep ℱ as text."""
    return Keeper().read()
"#,
    );
    let data = fixture.scan();
    let edges = edges(&data);
    for expected in [
        (path, "src/pkg/unicode.py::f", "calls"),
        (path, "src/pkg/model.py::Record", "imports"),
        (path, "src/pkg/model.py::factory", "calls"),
        (
            "src/pkg/unicode.py::Keeper.__init__",
            "src/pkg/model.py::Record",
            "constructs",
        ),
        (
            "src/pkg/unicode.py::Keeper.read",
            "src/pkg/model.py::Record.read",
            "calls",
        ),
        (
            "src/pkg/unicode.py::consumer",
            "src/pkg/unicode.py::Keeper.read",
            "calls",
        ),
    ] {
        assert!(edges.contains_key(&expected), "missing {expected:?}");
    }
    let file = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == path)
        .unwrap();
    assert_eq!(file["definitions"][0]["name"], "f");
    let consumer = data["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == "src/pkg/unicode.py::consumer")
        .unwrap();
    assert_eq!(consumer["signature"], "def consumer(label='ℱ')");
    assert_eq!(consumer["docstring"], "Keep ℱ as text.");
}

#[test]
fn python_relinks_after_syntax_error_repair_and_removal() {
    let mut fixture = Fixture::new();
    let path = "src/pkg/model.py";
    fixture.scan();
    assert!(!fixture.repository.scan().unwrap());

    fixture.write(path, "class Record(\n");
    let data = fixture.scan();
    let broken_file = data["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == path)
        .unwrap();
    assert!(broken_file["parse_error"].is_string());
    assert!(
        !edges(&data)
            .keys()
            .any(|(_, target, _)| target.starts_with("src/pkg/model.py::"))
    );

    fixture.write(path, "class Record:\n    def read(self): return 42\n");
    let data = fixture.scan();
    assert!(
        edges(&data)
            .keys()
            .any(|(_, target, _)| *target == "src/pkg/model.py::Record.read")
    );

    fs::remove_file(fixture.root.path().join(path)).unwrap();
    let data = fixture.scan();
    assert_eq!(data["changes"]["removed"], json!([path]));
    assert!(
        !data["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|symbol| symbol["file"] == path)
    );
}

use super::*;
use crate::Graph;
use crate::source::{Language, Parsers};
use serde_json::Value;

fn graph(sources: &[(&str, &str)]) -> Graph {
    let mut parsers = Parsers::new();
    let parsed: Vec<_> = sources
        .iter()
        .map(|&(path, source)| {
            let file = parsers.parse(Language::JavaScript, source.as_bytes(), String::new());
            assert!(file.error.is_none(), "{path}: {:?}", file.error);
            (path.to_owned(), file)
        })
        .collect();
    let files = parsed
        .iter()
        .map(|(path, f)| {
            (
                path.clone(),
                AnalysisFile {
                    root: f.tree.as_ref().map(|t| Node::Live(t.root_node())),
                    text: &f.text,
                    error: f.error.as_deref(),
                },
            )
        })
        .collect();
    let mut graph = Graph::default();
    analyze(&files, &mut graph).unwrap();
    graph
}

fn lines<'a>(graph: &'a Graph, source: &str, target: &str, kind: &str) -> Option<&'a Value> {
    graph
        .symbol_edges
        .iter()
        .find(|edge| edge["source"] == source && edge["target"] == target && edge["kind"] == kind)
        .map(|edge| &edge["lines"])
}

#[test]
fn named_default_and_namespace_imports_follow_the_exporting_file() {
    let graph = graph(&[
        ("lib/fake.js", "export function run() {}"),
        (
            "lib/real.mjs",
            "export function run() {}\nexport default function start() {}\nfunction hidden() {}",
        ),
        (
            "lib/reexport.js",
            "export { run as launch, default as boot } from './real.mjs';",
        ),
        (
            "ui/app.jsx",
            "import main, {run as go} from '../lib/real.mjs';
import * as api from '../lib/real.mjs';
import { launch, boot } from '../lib/reexport';
import { hidden } from '../lib/real.mjs';
import { run as foreign } from 'external';
const invoke = () => {
  go();
  main();
  api.run();
  api['default']();
  launch();
  boot();
  hidden();
  foreign();
};
",
        ),
    ]);
    assert_eq!(
        lines(&graph, "ui/app.jsx::invoke", "lib/real.mjs::run", "calls"),
        Some(&json!([7, 9, 11]))
    );
    assert_eq!(
        lines(&graph, "ui/app.jsx::invoke", "lib/real.mjs::start", "calls"),
        Some(&json!([8, 10, 12]))
    );
    assert_eq!(
        lines(&graph, "ui/app.jsx", "lib/real.mjs::run", "imports"),
        Some(&json!([1, 3]))
    );
    assert_eq!(
        lines(&graph, "ui/app.jsx", "lib/real.mjs", "imports"),
        Some(&json!([2]))
    );
    assert!(!graph.symbol_edges.iter().any(|edge| matches!(
        edge["target"].as_str(),
        Some("lib/fake.js::run" | "lib/real.mjs::hidden")
    )));
    assert!(graph.edges.contains(
        &json!({"importer": "ui/app.jsx", "dependency": "lib/reexport.js", "lines": [3]})
    ));
}

#[test]
fn class_members_are_traced_through_known_receivers() {
    let graph = graph(&[
        ("api/base.js", "export default class Base {}"),
        (
            "api/result.js",
            "import Base from './base.js';
/** Render result. */
export default class Result extends Base {
  render() { const make = () => this.fragment(); return make(); }
  fragment() {}
  static create() { return new Result(); }
  static render() {}
}
",
        ),
        (
            "index.cjs",
            "import Result from './api/result.js';
const result = new Result();
const make = () => {
  result.render();
  Result.render();
  Result.fragment();
};
",
        ),
    ]);
    assert_eq!(
        lines(
            &graph,
            "api/result.js::Result",
            "api/base.js::Base",
            "inherits"
        ),
        Some(&json!([3]))
    );
    assert_eq!(
        lines(
            &graph,
            "api/result.js::Result.render.make",
            "api/result.js::Result.fragment",
            "calls"
        ),
        Some(&json!([4]))
    );
    assert_eq!(
        lines(
            &graph,
            "api/result.js::Result.create",
            "api/result.js::Result",
            "constructs"
        ),
        Some(&json!([6]))
    );
    assert_eq!(
        lines(&graph, "index.cjs", "api/result.js::Result", "constructs"),
        Some(&json!([2]))
    );
    assert_eq!(
        lines(
            &graph,
            "index.cjs::make",
            "api/result.js::Result.render",
            "calls"
        ),
        Some(&json!([4]))
    );
    assert_eq!(
        lines(
            &graph,
            "index.cjs::make",
            "api/result.js::Result.render@7",
            "calls"
        ),
        Some(&json!([5]))
    );
    assert_eq!(
        lines(
            &graph,
            "index.cjs::make",
            "api/result.js::Result.fragment",
            "calls"
        ),
        None
    );
    let class = graph
        .symbols
        .iter()
        .find(|symbol| symbol["id"] == "api/result.js::Result")
        .unwrap();
    assert_eq!(class["docstring"], "Render result.");
}

#[test]
fn inherited_and_super_calls_follow_static_and_instance_members() {
    let graph = graph(&[
        (
            "base.js",
            "export class Base { run() {} static build() {} }",
        ),
        (
            "child.js",
            "import { Base } from './base.js';
class Middle extends Base {}
class Child extends Middle {
  own() { super.run(); this.run(); }
  static own() { super.build(); this.build(); }
}
new Child().run();
Child.build();
class Override extends Child {
  run() { super.run(); this.run(); }
  static build() { super.build(); this.build(); }
}
new Override().run();
Override.build();
",
        ),
    ]);
    for (source, target, expected) in [
        ("child.js::Child.own", "base.js::Base.run", 4),
        ("child.js::Child.own@5", "base.js::Base.build", 5),
        ("child.js", "base.js::Base.run", 7),
        ("child.js", "base.js::Base.build", 8),
        ("child.js::Override.run", "base.js::Base.run", 10),
        ("child.js::Override.run", "child.js::Override.run", 10),
        ("child.js::Override.build", "base.js::Base.build", 11),
        ("child.js::Override.build", "child.js::Override.build", 11),
        ("child.js", "child.js::Override.run", 13),
        ("child.js", "child.js::Override.build", 14),
    ] {
        assert_eq!(
            lines(&graph, source, target, "calls"),
            Some(&json!([expected])),
            "{source} calls {target}"
        );
    }
}

#[test]
fn inherited_calls_stop_at_shadows_ambiguous_bases_and_cycles() {
    let graph = graph(&[(
        "app.js",
        "\
class Base { run() {} static build() {} }
class Field extends Base { run = () => {}; static build = anything; }
class Computed extends Base { [key]() {} }
class Mutated extends Base {}
class Dynamic extends mixin(Base) {}
class Left extends Right { run() { super.run(); } }
class Right extends Left {}
class Cycle extends Cycle { run() { super.run(); } }
const mutable = new Mutated();
mutable.run = replacement;
function use() {
  new Field().run();
  Field.build();
  new Computed().run();
  mutable.run();
  new Dynamic().run();
  new Left().unknown();
}
",
    )]);
    let forbidden = ["app.js::use", "app.js::Left.run", "app.js::Cycle.run"];
    assert!(
        !graph.symbol_edges.iter().any(|edge| {
            edge["kind"] == "calls" && forbidden.contains(&edge["source"].as_str().unwrap())
        }),
        "{:?}",
        graph.symbol_edges
    );
}

#[test]
fn lexical_shadowing_and_mutation_block_misleading_references() {
    let graph = graph(&[
        ("api.js", "export function read() {}"),
        (
            "main.js",
            "import { read } from './api.js';
read();
function parameter(read) { read(); }
function pattern({read}) { read(); }
function varShadow() { if (true) { var read; } read(); }
function loops(items) { for (const read of items) read(); }
function handle() { try {} catch (read) { read(); } }
function blocks() {
  read();
  { read(); const read = () => {}; }
  read();
}
function defaults(input = read()) { var read; }
let reassign = () => {};
function twisted() { reassign(); reassign = input; }
",
        ),
    ]);
    let incoming: Vec<_> = graph
        .symbol_edges
        .iter()
        .filter(|edge| edge["target"] == "api.js::read" && edge["kind"] == "calls")
        .cloned()
        .collect();
    assert_eq!(
        incoming,
        vec![
            json!({"source":"main.js", "target":"api.js::read", "kind":"calls", "lines":[2]}),
            json!({"source":"main.js::blocks", "target":"api.js::read", "kind":"calls", "lines":[9, 11]}),
            json!({"source":"main.js::defaults", "target":"api.js::read", "kind":"calls", "lines":[13]}),
        ]
    );
    assert_eq!(
        lines(&graph, "main.js::blocks", "main.js::blocks.read", "calls"),
        Some(&json!([10]))
    );
    assert_eq!(
        lines(&graph, "main.js::twisted", "main.js::reassign", "calls"),
        None
    );
}

#[test]
fn jsx_tags_resolve_components_but_skip_host_elements() {
    let graph = graph(&[
        (
            "components/index.jsx",
            "export const Widget = () => <div />;",
        ),
        (
            "app.jsx",
            "import * as widgets from './components';
const Render = () => <section><widgets.Widget /><span /></section>;
function span() {}
",
        ),
    ]);
    assert_eq!(
        lines(
            &graph,
            "app.jsx::Render",
            "components/index.jsx::Widget",
            "references"
        ),
        Some(&json!([2]))
    );
    assert_eq!(
        lines(&graph, "app.jsx::Render", "app.jsx::span", "references"),
        None
    );
}

#[test]
fn holds_edges_when_a_method_or_constructor_is_uncertain() {
    let graph = graph(&[(
        "app.js",
        "\
const fn = () => {};
class Widget {
  run() {}
  static run() {}
}
class Dynamic {
  run() {}
  [key]() {}
}
const widget = new Widget();
widget.run = replacement;
function use() {
  new fn();
  new Widget.run();
  Widget.run();
  widget.run();
  new Dynamic().run();
}
",
    )]);
    let calls: Vec<_> = graph
        .symbol_edges
        .iter()
        .filter(|edge| edge["source"] == "app.js::use" && edge["kind"] == "calls")
        .collect();
    assert_eq!(
        calls,
        vec![&json!({
        "source": "app.js::use", "target": "app.js::Widget.run@4", "kind": "calls", "lines": [15]
        })]
    );
    assert_eq!(
        lines(&graph, "app.js::use", "app.js::fn", "constructs"),
        None
    );
    assert_eq!(
        lines(&graph, "app.js::use", "app.js::Widget.run@4", "constructs"),
        None
    );
    assert_eq!(
        lines(&graph, "app.js::use", "app.js::Dynamic", "constructs"),
        Some(&json!([17]))
    );
}

#[test]
fn frontend_has_a_real_cross_file_symbol_edge() {
    let graph = graph(&[
        ("web/app.js", include_str!("../../web/app.js")),
        ("web/graph.js", include_str!("../../web/graph.js")),
        ("web/unrelated.js", "export function repositoryDrawing() {}"),
    ]);
    let caller = "web/app.js::graphPanel.refresh";
    let target = "web/graph.js::repositoryDrawing";
    let line = include_str!("../../web/app.js")
        .lines()
        .position(|line| line.contains("const diagram = repositoryDrawing("))
        .unwrap()
        + 1;
    assert_eq!(lines(&graph, caller, target, "calls"), Some(&json!([line])));
    assert_eq!(
        lines(
            &graph,
            caller,
            "web/unrelated.js::repositoryDrawing",
            "calls"
        ),
        None
    );
}

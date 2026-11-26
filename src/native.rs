use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;

use serde_json::json;
use tree_sitter::Node;

use crate::source::Language;
use crate::{Graph, SourceFile};

mod go;
mod rust;
mod zig;

pub(crate) use go::GoFile;

type SymbolId = usize;

#[derive(Clone, Copy)]
struct File<'a> {
    path: &'a str,
    text: &'a str,
    root: Node<'a>,
    owner: SymbolId,
}

impl<'a> File<'a> {
    fn text(self, node: Node<'a>) -> &'a str {
        &self.text[node.byte_range()]
    }
}

struct Symbol<'a> {
    id: String,
    parent: Option<SymbolId>,
    path: &'a str,
    name: &'a str,
    qualname: String,
    kind: &'static str,
    line: usize,
    end_line: usize,
    signature: &'a str,
    docstring: Cow<'a, str>,
}

struct Location {
    line: usize,
    end_line: usize,
    column: usize,
    signature: Range<usize>,
}

impl Location {
    fn new(node: Node<'_>, body: Option<Node<'_>>) -> Self {
        let end = node.end_position();
        let signature_end = body.map_or(node.end_byte(), |body| body.start_byte());
        Self {
            line: line(node),
            end_line: end.row + usize::from(end.column != 0 || end.row == 0),
            column: node.start_position().column + 1,
            signature: node.start_byte()..signature_end,
        }
    }
}

struct Description<'a, 'location> {
    name: &'a str,
    kind: &'static str,
    location: &'location Location,
    signature: &'a str,
    docstring: Cow<'a, str>,
}

#[derive(Default)]
struct Output<'a> {
    symbols: Vec<Symbol<'a>>,
    ids: HashSet<String>,
    links: BTreeMap<(SymbolId, SymbolId, &'static str), BTreeSet<usize>>,
    imports: BTreeMap<(&'a str, &'a str), BTreeSet<usize>>,
}

pub(crate) fn analyze(
    files: &BTreeMap<String, SourceFile>,
    go_manifests: &BTreeMap<String, String>,
    graph: &mut Graph,
) {
    let mut output = Output::default();
    let mut rust = Vec::new();
    let mut go = Vec::new();
    let mut zig = Vec::new();
    let mut nodes = Vec::new();
    for (path, file) in files {
        let target = match Language::for_path(path) {
            Some(Language::Rust) => &mut rust,
            Some(Language::Zig) => &mut zig,
            Some(Language::Go) => {
                let owner = file.go.as_deref().map(|facts| {
                    let file = go::ParsedFile::new(path, &file.text, facts, &mut output);
                    go.push(file);
                    file.owner
                });
                nodes.push((path.as_str(), file, owner));
                continue;
            }
            _ => continue,
        };
        let owner = file.tree.as_ref().map(|tree| {
            let root = tree.root_node();
            let mut parsed = File {
                path,
                text: &file.text,
                root,
                owner: 0,
            };
            parsed.owner = output.symbol(parsed, None, root, path, "module", Some(root));
            target.push(parsed);
            parsed.owner
        });
        nodes.push((path.as_str(), file, owner));
    }
    rust::analyze(&rust, &mut output);
    go::analyze(&go, go_manifests, &mut output);
    zig::analyze(&zig, &mut output);
    output.emit(nodes, graph);
}

impl<'a> Output<'a> {
    fn symbol(
        &mut self,
        file: File<'a>,
        parent: Option<SymbolId>,
        node: Node<'a>,
        name: &'a str,
        kind: &'static str,
        body: Option<Node<'a>>,
    ) -> SymbolId {
        let location = Location::new(node, body);
        let docstring = if parent.is_some() {
            Cow::Owned(documentation(file.text, node, false))
        } else {
            Cow::Borrowed("")
        };
        self.define(
            file.path,
            parent,
            Description {
                name,
                kind,
                location: &location,
                signature: file.text[location.signature.clone()].trim(),
                docstring,
            },
        )
    }

    fn define(
        &mut self,
        path: &'a str,
        parent: Option<SymbolId>,
        desc: Description<'a, '_>,
    ) -> SymbolId {
        let Description {
            name,
            kind,
            location,
            signature,
            docstring,
        } = desc;
        let Location {
            line,
            end_line,
            column,
            ..
        } = *location;
        let qualname = parent.map_or_else(String::new, |parent| {
            let prefix = &self.symbols[parent].qualname;
            if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}.{name}")
            }
        });
        let mut id = if parent.is_some() {
            format!("{path}::{qualname}")
        } else {
            path.to_owned()
        };
        if !self.ids.insert(id.clone()) {
            id.push_str(&format!("@{line}:{column}"));
            self.ids.insert(id.clone());
        }
        let symbol = self.symbols.len();
        self.symbols.push(Symbol {
            id,
            parent,
            path,
            name,
            qualname,
            kind,
            line,
            end_line,
            signature,
            docstring,
        });
        symbol
    }

    fn link(&mut self, source: SymbolId, target: SymbolId, kind: &'static str, line: usize) {
        self.links
            .entry((source, target, kind))
            .or_default()
            .insert(line);
    }

    fn import(&mut self, source: SymbolId, target: SymbolId, line: usize) {
        let from = self.symbols[source].path;
        let to = self.symbols[target].path;
        if from != to {
            self.imports.entry((from, to)).or_default().insert(line);
        }
        self.link(source, target, "imports", line);
    }

    fn emit(self, nodes: Vec<(&str, &SourceFile, Option<SymbolId>)>, graph: &mut Graph) {
        let mut children: HashMap<SymbolId, Vec<&Symbol<'_>>> = HashMap::new();
        for symbol in &self.symbols {
            if let Some(parent) = symbol.parent {
                children.entry(parent).or_default().push(symbol);
            }
        }
        for (path, source, owner) in nodes {
            let definitions = owner
                .and_then(|owner| children.get(&owner))
                .into_iter()
                .flatten()
                .map(|symbol| {
                    json!({
                        "name": symbol.name, "kind": symbol.kind, "line": symbol.line,
                    })
                })
                .collect::<Vec<_>>();
            graph.nodes.push(json!({
                "id": path, "module": path.rsplit_once('.').map(|(stem, _)| stem),
                "definitions": definitions, "parse_error": source.error,
            }));
        }
        for symbol in &self.symbols {
            let summary = symbol.docstring.split("\n\n").next().unwrap_or("");
            graph.symbols.push(json!({
                "id": symbol.id, "parent": symbol.parent.map(|parent| &self.symbols[parent].id),
                "file": symbol.path, "name": symbol.name, "qualname": symbol.qualname,
                "kind": symbol.kind, "line": symbol.line, "end_line": symbol.end_line,
                "signature": symbol.signature, "docstring": symbol.docstring, "summary": summary,
            }));
        }
        for ((source, target, kind), lines) in self.links {
            graph.symbol_edges.push(json!({
                "source": self.symbols[source].id, "target": self.symbols[target].id,
                "kind": kind, "lines": lines,
            }));
        }
        for ((importer, dependency), lines) in self.imports {
            graph
                .edges
                .push(json!({"importer": importer, "dependency": dependency, "lines": lines}));
        }
    }
}

fn documentation(source: &str, node: Node<'_>, go: bool) -> String {
    let mut lines = Vec::new();
    let mut previous = node;
    while let Some(comment) = previous.prev_named_sibling() {
        if comment.end_position().row + 1 != previous.start_position().row {
            break;
        }
        if comment.kind() != "attribute_item" {
            let text = source[comment.byte_range()].trim();
            let Some(doc) = text
                .strip_prefix("///")
                .or_else(|| if go { text.strip_prefix("//") } else { None })
            else {
                break;
            };
            lines.push(doc.trim());
        }
        previous = comment;
    }
    lines.reverse();
    lines.join("\n")
}

fn children<'a>(node: Node<'a>) -> impl Iterator<Item = Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .collect::<Vec<_>>()
        .into_iter()
}

fn child<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    children(node).find(|node| node.kind() == kind)
}

fn token(node: Node<'_>, kind: &str) -> bool {
    token_node(node, kind).is_some()
}

fn token_node<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|node| node.kind() == kind)
}

fn line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

fn dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn relative_path(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') || path.contains(['\\', '\0']) {
        return None;
    }
    let mut parts = dir
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn unique<K: Eq + Hash, V>(map: &mut HashMap<K, Option<V>>, key: K, value: V) {
    map.entry(key)
        .and_modify(|existing| *existing = None)
        .or_insert(Some(value));
}

#[derive(Default)]
struct Locals<'a, T> {
    names: HashMap<&'a str, Vec<(Range<usize>, T)>>,
}

impl<'a, T: Copy> Locals<'a, T> {
    fn bind(&mut self, name: &'a str, range: Range<usize>, binding: T) {
        self.names.entry(name).or_default().push((range, binding));
    }

    fn get(&self, name: &str, node: Node<'_>) -> Option<T> {
        let position = node.start_byte();
        self.names
            .get(name)?
            .iter()
            .filter(|(range, _)| range.contains(&position))
            .max_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)))
            .map(|(_, binding)| *binding)
    }
}

fn enclosing_end(node: Node<'_>, scopes: &[&str]) -> usize {
    let mut ancestor = node;
    while let Some(parent) = ancestor.parent() {
        if scopes.contains(&parent.kind()) {
            return parent.end_byte();
        }
        ancestor = parent;
    }
    ancestor.end_byte()
}

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;
use std::ops::Range;

use crate::syntax::{AnalysisFile, Node};
use serde_json::json;

use crate::GraphWriter;
use crate::source::Language;

mod declarations;
mod go;
mod rust;
mod zig;

pub(crate) use go::{GoFile, declare_go, directory_files, resolve_go, update_go};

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

#[derive(serde::Serialize, serde::Deserialize)]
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
    segment: Option<&'location str>,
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
    language: Language,
    files: &BTreeMap<String, AnalysisFile>,
    graph: &mut impl GraphWriter,
) -> anyhow::Result<()> {
    let mut output = Output::default();
    let mut parsed_files = Vec::new();
    let mut nodes = Vec::new();
    for (path, file) in files {
        let owner = file.root.map(|root| {
            let mut parsed = File {
                path,
                text: file.text,
                root,
                owner: 0,
            };
            parsed.owner = output.symbol(parsed, None, root, path, "module", Some(root));
            parsed_files.push(parsed);
            parsed.owner
        });
        nodes.push((path.as_str(), file.error, owner));
    }
    match language {
        Language::Rust => rust::analyze(&parsed_files, &mut output, graph.wants_references()),
        Language::Zig => zig::analyze(&parsed_files, &mut output, graph.wants_references()),
        Language::Ruby => {
            for file in parsed_files {
                declarations::ruby(file, file.root, file.owner, None, &mut output);
            }
        }
        Language::TypeScript | Language::Tsx => {
            for file in parsed_files {
                declarations::typescript(file, file.root, file.owner, &mut output);
            }
        }
        _ => unreachable!("language has its own analyzer"),
    }
    output.emit(nodes, graph)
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
                segment: None,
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
            segment,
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
        let segment = segment.unwrap_or(name);
        let qualname = parent.map_or_else(String::new, |parent| {
            let prefix = &self.symbols[parent].qualname;
            if prefix.is_empty() {
                segment.to_owned()
            } else {
                format!("{prefix}.{segment}")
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

    fn emit(
        self,
        nodes: Vec<(&str, Option<&str>, Option<SymbolId>)>,
        graph: &mut impl GraphWriter,
    ) -> anyhow::Result<()> {
        let mut children: HashMap<SymbolId, Vec<&Symbol<'_>>> = HashMap::new();
        for symbol in &self.symbols {
            if let Some(parent) = symbol.parent {
                children.entry(parent).or_default().push(symbol);
            }
        }
        for (path, error, owner) in nodes {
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
            let module = path
                .rsplit_once('.')
                .filter(|(_, extension)| !extension.contains('/'))
                .map_or(path, |(stem, _)| stem);
            graph.node(json!({
                "id": path, "module": module,
                "definitions": definitions, "parse_error": error,
            }))?;
        }
        for symbol in &self.symbols {
            let summary = symbol.docstring.split("\n\n").next().unwrap_or("");
            graph.symbol(json!({
                "id": symbol.id, "parent": symbol.parent.map(|parent| &self.symbols[parent].id),
                "file": symbol.path, "name": symbol.name, "qualname": symbol.qualname,
                "kind": symbol.kind, "line": symbol.line, "end_line": symbol.end_line,
                "signature": symbol.signature, "docstring": symbol.docstring, "summary": summary,
            }))?;
        }
        for ((source, target, kind), lines) in self.links {
            graph.reference(json!({
                "source": self.symbols[source].id, "target": self.symbols[target].id,
                "kind": kind, "lines": lines,
            }))?;
        }
        for ((importer, dependency), lines) in self.imports {
            graph
                .import(json!({"importer": importer, "dependency": dependency, "lines": lines}))?;
        }
        Ok(())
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
    node.children().filter(|n| n.is_named())
}

fn child<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    children(node).find(|node| node.kind() == kind)
}

fn token(node: Node<'_>, kind: &str) -> bool {
    token_node(node, kind).is_some()
}

fn token_node<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    node.children().find(|node| node.kind() == kind)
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

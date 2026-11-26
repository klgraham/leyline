use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::Serialize;
use serde_json::{Value, json};

use crate::Graph;

use super::LineRange;

#[derive(Clone, Copy, Serialize)]
pub(super) struct Symbol<'a> {
    pub(super) id: &'a str,
    pub(super) file: &'a str,
    kind: &'a str,
    name: &'a str,
    qualname: &'a str,
    line: usize,
    end_line: usize,
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().expect("string field in graph")
}

pub(super) struct Symbols<'a> {
    by_id: BTreeMap<&'a str, Symbol<'a>>,
    by_file: BTreeMap<&'a str, Vec<Symbol<'a>>>,
}

impl<'a> Symbols<'a> {
    pub(super) fn new(graph: &'a Graph) -> Self {
        let mut index = Self {
            by_id: BTreeMap::new(),
            by_file: BTreeMap::new(),
        };
        for value in &graph.symbols {
            let line = value["line"].as_u64().unwrap_or(1) as usize;
            let symbol = Symbol {
                id: field(value, "id"),
                file: field(value, "file"),
                kind: field(value, "kind"),
                name: field(value, "name"),
                qualname: field(value, "qualname"),
                line,
                end_line: (value["end_line"].as_u64().unwrap_or(line as u64) as usize).max(line),
            };
            index.by_id.insert(symbol.id, symbol);
            if symbol.kind != "module" {
                index.by_file.entry(symbol.file).or_default().push(symbol);
            }
        }
        index
    }

    pub(super) fn get(&self, id: &str) -> Option<Symbol<'a>> {
        self.by_id.get(id).copied()
    }

    pub(super) fn in_file(&self, path: Option<&str>) -> &[Symbol<'a>] {
        path.and_then(|path| self.by_file.get(path))
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn touched(
        &self,
        path: Option<&str>,
        ranges: &[LineRange],
    ) -> (BTreeSet<&'a str>, bool) {
        let mut active = BTreeSet::new();
        let mut events = Vec::new();
        for symbol in self.in_file(path) {
            let key = (symbol.end_line - symbol.line, symbol.id);
            events.push((symbol.line, true, key));
            events.push((symbol.end_line + 1, false, key));
        }
        events.sort_unstable();
        let mut hits = BTreeSet::new();
        let mut unowned = false;
        let mut from = 1;
        // Visit line segments with a constant set of enclosing declarations.
        for (point, opens, key) in events {
            if from < point && overlaps(ranges, from, point - 1) {
                if let Some((width, _)) = active.first().copied() {
                    hits.extend(
                        active
                            .iter()
                            .take_while(|(span, _)| *span == width)
                            .map(|(_, id)| *id),
                    );
                } else {
                    unowned = true;
                }
            }
            if opens {
                active.insert(key);
            } else {
                active.remove(&key);
            }
            from = point;
        }
        if ranges.last().is_some_and(|range| range.end >= from) {
            unowned = true;
        }
        (hits, unowned)
    }
}

fn overlaps(ranges: &[LineRange], from: usize, end: usize) -> bool {
    ranges
        .get(ranges.partition_point(|range| range.end < from))
        .is_some_and(|range| range.start <= end)
}

#[derive(Serialize)]
pub(super) struct ChangedSymbol<'a> {
    status: &'static str,
    pub(super) before: Option<Symbol<'a>>,
    pub(super) after: Option<Symbol<'a>>,
}

pub(super) fn changed_symbols<'a>(
    old: &[Symbol<'a>],
    new: &[Symbol<'a>],
    old_hits: &BTreeSet<&str>,
    new_hits: &BTreeSet<&str>,
    renamed: bool,
    old_incomplete: bool,
    new_incomplete: bool,
) -> Vec<ChangedSymbol<'a>> {
    if !renamed && old_hits.is_empty() && new_hits.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut used = BTreeSet::new();
    let old_names = unique_names(old);
    let new_names = unique_names(new);
    for &before in old {
        let key = (before.kind, before.qualname);
        let after = old_names[&key].and_then(|_| new_names.get(&key).copied().flatten());
        if let Some(after) = after {
            used.insert(after.id);
        }
        if renamed || old_hits.contains(before.id) || after.is_some_and(|s| new_hits.contains(s.id))
        {
            let status = match (after, renamed) {
                (Some(_), true) => "moved",
                (Some(_), false) => "modified",
                (None, _) if new_incomplete => "unresolved",
                (None, _) => "removed",
            };
            results.push(ChangedSymbol {
                status,
                before: Some(before),
                after,
            });
        }
    }
    for &after in new {
        if !used.contains(after.id) && (renamed || new_hits.contains(after.id)) {
            results.push(ChangedSymbol {
                status: if old_incomplete {
                    "unresolved"
                } else {
                    "added"
                },
                before: None,
                after: Some(after),
            });
        }
    }
    results
}

type NameIndex<'a> = BTreeMap<(&'a str, &'a str), Option<Symbol<'a>>>;

fn unique_names<'a>(symbols: &[Symbol<'a>]) -> NameIndex<'a> {
    let mut index = BTreeMap::new();
    for &symbol in symbols {
        index
            .entry((symbol.kind, symbol.qualname))
            .and_modify(|entry| *entry = None)
            .or_insert(Some(symbol));
    }
    index
}

type GoEdges<'a> = BTreeMap<(&'a str, &'a str, &'a str), &'a [Value]>;

pub(super) fn go_edges<'a>(
    graph: &'a Graph,
    symbols: &Symbols<'a>,
    comparable: impl Fn(&str) -> bool,
) -> GoEdges<'a> {
    let mut edges = BTreeMap::new();
    for value in &graph.symbol_edges {
        let source = field(value, "source");
        if symbols
            .get(source)
            .is_some_and(|symbol| symbol.file.ends_with(".go") && comparable(symbol.file))
        {
            let key = (source, field(value, "target"), field(value, "kind"));
            let lines = value["lines"].as_array().map_or(&[][..], Vec::as_slice);
            edges.insert(key, lines);
        }
    }
    edges
}

#[derive(Default)]
pub(super) struct ResolutionTargets<'a> {
    pub(super) before: Vec<&'a str>,
    pub(super) after: Vec<&'a str>,
}

pub(super) fn changed_resolutions<'a>(
    before: &GoEdges<'a>,
    after: &GoEdges<'a>,
) -> BTreeMap<(&'a str, &'a str, u64), ResolutionTargets<'a>> {
    type Sites<'a> = BTreeMap<(&'a str, &'a str, u64), ResolutionTargets<'a>>;
    let mut sites: Sites<'a> = BTreeMap::new();
    for (old_side, ours, theirs) in [(true, before, after), (false, after, before)] {
        for (&key @ (source, target, kind), &lines) in ours {
            let other = theirs.get(&key).copied().unwrap_or_default();
            if lines == other {
                continue;
            }
            for line in lines
                .iter()
                .filter(|line| !other.contains(line))
                .filter_map(Value::as_u64)
            {
                let site = sites.entry((source, kind, line)).or_default();
                if old_side {
                    site.before.push(target);
                } else {
                    site.after.push(target);
                }
            }
        }
    }
    sites
}

#[derive(Clone, Copy)]
struct Edge<'a> {
    source: &'a str,
    target: &'a str,
    kind: &'a str,
    lines: &'a Value,
}

pub(super) struct Node<'a> {
    pub(super) id: &'a str,
    pub(super) distance: usize,
}

pub(super) struct Reach<'a> {
    nodes: Vec<Node<'a>>,
    parents: HashMap<&'a str, Edge<'a>>,
    depth_limited: bool,
}

impl<'a> Reach<'a> {
    pub(super) fn symbols(graph: &'a Graph, seeds: &BTreeSet<&'a str>, max_depth: usize) -> Self {
        let edges = graph.symbol_edges.iter().map(|value| Edge {
            source: field(value, "source"),
            target: field(value, "target"),
            kind: field(value, "kind"),
            lines: &value["lines"],
        });
        Self::traverse(edges, seeds, max_depth)
    }

    pub(super) fn files(graph: &'a Graph, seeds: &BTreeSet<&'a str>, max_depth: usize) -> Self {
        let edges = graph.edges.iter().map(|value| Edge {
            source: field(value, "importer"),
            target: field(value, "dependency"),
            kind: "imports",
            lines: &value["lines"],
        });
        Self::traverse(edges, seeds, max_depth)
    }

    fn traverse(
        edges: impl Iterator<Item = Edge<'a>>,
        seeds: &BTreeSet<&'a str>,
        max_depth: usize,
    ) -> Self {
        let mut graph: HashMap<&str, Vec<Edge<'_>>> = HashMap::new();
        if !seeds.is_empty() {
            for edge in edges {
                graph.entry(edge.target).or_default().push(edge);
            }
            for edges in graph.values_mut() {
                edges.sort_unstable_by_key(|edge| (edge.source, edge.kind));
            }
        }

        let mut queue: VecDeque<_> = seeds
            .iter()
            .copied()
            .map(|id| Node { id, distance: 0 })
            .collect();
        let mut nodes = Vec::new();
        let mut parents = HashMap::new();
        let mut depth_limited = false;
        while let Some(node) = queue.pop_front() {
            if let Some(edges) = graph.get(node.id) {
                for &edge in edges {
                    if seeds.contains(edge.source) || parents.contains_key(edge.source) {
                        continue;
                    }
                    if node.distance == max_depth {
                        depth_limited = true;
                        continue;
                    }
                    parents.insert(edge.source, edge);
                    queue.push_back(Node {
                        id: edge.source,
                        distance: node.distance + 1,
                    });
                }
            }
            if node.distance != 0 {
                nodes.push(node);
            }
        }
        Self {
            nodes,
            parents,
            depth_limited,
        }
    }

    pub(super) fn depth_limited(&self) -> bool {
        self.depth_limited
    }

    pub(super) fn dependents(&self) -> &[Node<'a>] {
        &self.nodes
    }

    pub(super) fn witness(&self, mut id: &'a str, symbols: Option<&Symbols<'a>>) -> Vec<Value> {
        let mut result = Vec::new();
        while let Some(edge) = self.parents.get(id) {
            let source_file = symbols
                .and_then(|index| index.get(edge.source))
                .map_or(edge.source, |s| s.file);
            let target_file = symbols
                .and_then(|index| index.get(edge.target))
                .map_or(edge.target, |s| s.file);
            let lines = edge.lines.as_array().map_or(&[][..], Vec::as_slice);
            const LINE_LIMIT: usize = 20;
            result.push(json!({
                "source": edge.source,
                "source_file": source_file,
                "target": edge.target,
                "target_file": target_file,
                "kind": edge.kind,
                "lines": &lines[..lines.len().min(LINE_LIMIT)],
                "line_count": lines.len(),
            }));
            id = edge.target;
        }
        result
    }
}

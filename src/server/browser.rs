use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::query::{SymbolIndex, next_offset, symbol_location};
use crate::repository::Snapshot;

const MODULE_PAGE: usize = 40;
const GRAPH_SYMBOLS_PER_MODULE: usize = 10;
const GRAPH_EDGES: usize = 400;
const DETAIL_PAGE: usize = 50;
const REFERENCE_LINES: usize = 20;
const DETAIL_TEXT: usize = 4096;

pub(super) struct BrowserIndex {
    symbols: SymbolIndex,
    members: Vec<Vec<usize>>,
    nodes_by_id: HashMap<String, usize>,
    imports: Vec<ModuleImports>,
    definition_count: usize,
}

#[derive(Default)]
struct ModuleImports {
    incoming: Vec<usize>,
    outgoing: Vec<usize>,
}

pub(super) struct FocusQuery<'a> {
    pub id: &'a str,
    pub members_offset: usize,
    pub incoming_offset: usize,
    pub outgoing_offset: usize,
    pub local_outgoing_offset: usize,
}

impl BrowserIndex {
    pub(super) fn needed(snapshot: &Snapshot) -> bool {
        let graph = &snapshot.graph;
        graph.nodes.len() > MODULE_PAGE
            || graph.symbols.len() > MODULE_PAGE * GRAPH_SYMBOLS_PER_MODULE
            || graph.edges.len() > GRAPH_EDGES
            || graph.symbol_edges.len() > GRAPH_EDGES
    }

    pub(super) fn build(snapshot: &Snapshot) -> Self {
        let graph = &snapshot.graph;
        let symbols = SymbolIndex::build(graph, snapshot.revision);
        let mut members = vec![Vec::new(); graph.symbols.len()];
        let mut definition_count = 0;
        for (index, symbol) in graph.symbols.iter().enumerate() {
            if let Some(parent) = symbol["parent"].as_str() {
                definition_count += 1;
                if let Some(&parent) = symbols.by_id.get(parent) {
                    members[parent].push(index);
                }
            }
        }

        let nodes_by_id = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                (
                    node["id"].as_str().expect("node ID is a string").to_owned(),
                    index,
                )
            })
            .collect::<HashMap<_, _>>();
        let mut imports: Vec<_> = (0..graph.nodes.len())
            .map(|_| ModuleImports::default())
            .collect();
        for (index, edge) in graph.edges.iter().enumerate() {
            let importer = edge["importer"].as_str().and_then(|id| nodes_by_id.get(id));
            let dependency = edge["dependency"]
                .as_str()
                .and_then(|id| nodes_by_id.get(id));
            if let (Some(&importer), Some(&dependency)) = (importer, dependency) {
                imports[importer].outgoing.push(index);
                imports[dependency].incoming.push(index);
            }
        }
        Self {
            symbols,
            members,
            nodes_by_id,
            imports,
            definition_count,
        }
    }

    pub(super) fn module_page(
        &self,
        snapshot: &Snapshot,
        scan_error: Option<&str>,
        offset: usize,
    ) -> Value {
        let graph = &snapshot.graph;
        let total = graph.nodes.len();
        let offset = offset.min(total.saturating_sub(1) / MODULE_PAGE * MODULE_PAGE);
        let nodes = graph
            .nodes
            .iter()
            .skip(offset)
            .take(MODULE_PAGE)
            .map(compact_node)
            .collect::<Vec<_>>();
        let module_ids = nodes
            .iter()
            .filter_map(|node| node["id"].as_str())
            .collect::<HashSet<_>>();
        let mut symbol_ids = HashSet::new();
        let mut symbol_indexes = Vec::new();
        let mut symbols_omitted = false;
        for node in &nodes {
            let id = node["id"].as_str().expect("node ID is a string");
            let Some(&root) = self.symbols.by_id.get(id) else {
                continue;
            };
            symbol_ids.insert(root);
            symbol_indexes.push(root);
            for (count, child) in self
                .descendants(root)
                .take(GRAPH_SYMBOLS_PER_MODULE + 1)
                .enumerate()
            {
                if count == GRAPH_SYMBOLS_PER_MODULE {
                    symbols_omitted = true;
                    break;
                }
                symbol_ids.insert(child);
                symbol_indexes.push(child);
            }
        }
        let imports = (offset..offset + nodes.len())
            .flat_map(|index| self.imports[index].outgoing.iter())
            .map(|&index| &graph.edges[index])
            .filter(|edge| {
                edge["dependency"]
                    .as_str()
                    .is_some_and(|path| module_ids.contains(path))
            });
        let references = symbol_indexes
            .iter()
            .flat_map(|&index| self.symbols.edges[index].outgoing.iter())
            .map(|&index| &self.symbols.references[index])
            .filter(|edge| symbol_ids.contains(&edge.target))
            .map(|edge| &graph.symbol_edges[edge.index]);
        let mut edges = imports
            .take(GRAPH_EDGES + 1)
            .map(|edge| {
                json!({
                    "importer": edge["importer"], "dependency": edge["dependency"],
                })
            })
            .collect::<Vec<_>>();
        let mut symbol_edges = references
            .take(GRAPH_EDGES + 1)
            .map(compact_edge)
            .collect::<Vec<_>>();
        let edges_omitted = edges.len() > GRAPH_EDGES || symbol_edges.len() > GRAPH_EDGES;
        edges.truncate(GRAPH_EDGES);
        symbol_edges.truncate(GRAPH_EDGES);
        let changes = &snapshot.changes;
        json!({
            "schema_version": snapshot.schema_version, "repository": snapshot.repository,
            "revision": snapshot.revision, "scanned_at": snapshot.scanned_at,
            "scan_error": scan_error.map(|error| short_text(error, DETAIL_TEXT)),
            "nodes": nodes,
            "symbols": symbol_indexes.into_iter().map(|index| compact_symbol(&graph.symbols[index])).collect::<Vec<_>>(),
            "edges": edges, "symbol_edges": symbol_edges,
            "changes": {
                "added": &changes.added[..changes.added.len().min(DETAIL_PAGE)],
                "modified": &changes.modified[..changes.modified.len().min(DETAIL_PAGE)],
                "removed": &changes.removed[..changes.removed.len().min(DETAIL_PAGE)],
            },
            "browser": {
                "offset": offset, "page_size": MODULE_PAGE, "next_offset": next_offset(offset, nodes.len(), total),
                "modules": total, "definitions": self.definition_count, "symbols_omitted": symbols_omitted,
                "edges_omitted": edges_omitted, "changes_omitted":
                    changes.added.len().saturating_sub(DETAIL_PAGE)
                    + changes.modified.len().saturating_sub(DETAIL_PAGE)
                    + changes.removed.len().saturating_sub(DETAIL_PAGE),
            },
        })
    }

    pub(super) fn search(&self, snapshot: &Snapshot, query: &str, offset: usize) -> Value {
        let query = query.to_lowercase();
        let terms = query.split_whitespace().collect::<Vec<_>>();
        let (total, indexes) = self.symbols.search(&terms, offset, DETAIL_PAGE);
        let results = indexes
            .into_iter()
            .map(|index| compact_symbol(&snapshot.graph.symbols[index]))
            .collect::<Vec<_>>();
        json!({
            "revision": snapshot.revision, "offset": offset, "total": total, "page_size": DETAIL_PAGE,
            "next_offset": next_offset(offset, results.len(), total), "items": results,
        })
    }

    pub(super) fn focus(&self, snapshot: &Snapshot, query: FocusQuery<'_>) -> Option<Value> {
        let graph = &snapshot.graph;
        let symbol_index = self.symbols.by_id.get(query.id).copied();
        let module_index = self.nodes_by_id.get(query.id).copied();
        let mut members = Page::new(query.members_offset);
        let mut incoming = Page::new(query.incoming_offset);
        let mut outgoing = Page::new(query.outgoing_offset);
        let mut local_outgoing = Page::new(query.local_outgoing_offset);
        let (entity, file) = if let Some(index) = symbol_index {
            let symbol = &graph.symbols[index];
            members.extend(&self.members[index], |member| {
                compact_symbol(&graph.symbols[member])
            });
            local_outgoing.extend(&self.symbols.edges[index].outgoing, |position| {
                let edge = &self.symbols.references[position];
                relation(
                    &graph.symbol_edges[edge.index],
                    &graph.symbols[edge.target],
                    None,
                )
            });
            for origin in std::iter::once(index).chain(self.descendants(index)) {
                let links = &self.symbols.edges[origin];
                let source = (origin != index).then_some(&graph.symbols[origin]["qualname"]);
                incoming.extend(&links.incoming, |position| {
                    let edge = &self.symbols.references[position];
                    relation(
                        &graph.symbol_edges[edge.index],
                        &graph.symbols[edge.source],
                        source,
                    )
                });
                outgoing.extend(&links.outgoing, |position| {
                    let edge = &self.symbols.references[position];
                    relation(
                        &graph.symbol_edges[edge.index],
                        &graph.symbols[edge.target],
                        source,
                    )
                });
            }

            let file = symbol["file"]
                .as_str()
                .and_then(|id| self.nodes_by_id.get(id))
                .map(|&file| &graph.nodes[file]);
            (symbol_details(symbol), file)
        } else {
            let node = &graph.nodes[module_index?];
            (
                json!({ "id": node["id"], "file": node["id"], "name": node["id"], "kind": "module" }),
                Some(node),
            )
        };
        if let Some(index) = module_index {
            let imports = &self.imports[index];
            let row = |position: usize, key: &str| {
                let edge = &graph.edges[position];
                let peer = edge[key].as_str().expect("import endpoint is a path");
                let peer = &graph.nodes[self.nodes_by_id[peer]];
                json!({ "peer": { "id": peer["id"], "file": peer["id"], "name": peer["id"], "kind": "module" },
                    "origin": null, "kind": "imports", "lines": lines(edge), "line_count": line_count(edge) })
            };
            incoming.extend(&imports.incoming, |edge| row(edge, "importer"));
            outgoing.extend(&imports.outgoing, |edge| row(edge, "dependency"));
        }
        Some(json!({
            "revision": snapshot.revision, "entity": entity, "file": file.map(compact_node),
            "members": members.finish(), "incoming": incoming.finish(), "outgoing": outgoing.finish(),
            "local_outgoing": local_outgoing.finish(),
        }))
    }

    fn descendants(&self, root: usize) -> impl Iterator<Item = usize> + '_ {
        let mut stack = vec![self.members[root].iter()];
        std::iter::from_fn(move || {
            loop {
                if let Some(&child) = stack.last_mut()?.next() {
                    stack.push(self.members[child].iter());
                    return Some(child);
                }
                stack.pop();
            }
        })
    }
}

struct Page {
    offset: usize,
    total: usize,
    items: Vec<Value>,
}

impl Page {
    fn new(offset: usize) -> Self {
        Self {
            offset,
            total: 0,
            items: Vec::new(),
        }
    }

    fn extend(&mut self, indexes: &[usize], row: impl FnMut(usize) -> Value) {
        let skip = self.offset.saturating_sub(self.total);
        self.total += indexes.len();
        self.items.extend(
            indexes
                .iter()
                .skip(skip)
                .take(DETAIL_PAGE - self.items.len())
                .copied()
                .map(row),
        );
    }

    fn finish(self) -> Value {
        json!({
            "offset": self.offset, "page_size": DETAIL_PAGE, "total": self.total,
            "next_offset": next_offset(self.offset, self.items.len(), self.total), "items": self.items,
        })
    }
}

fn compact_node(node: &Value) -> Value {
    json!({
        "id": node["id"], "module": node["module"], "language": node["language"],
        "sha256": node["sha256"], "parse_error": node["parse_error"].as_str().map(|text| short_text(text, DETAIL_TEXT)),
    })
}

fn compact_symbol(symbol: &Value) -> Value {
    let mut detail = symbol_location(symbol);
    detail["parent"] = symbol["parent"].clone();
    detail
}

fn symbol_details(symbol: &Value) -> Value {
    let mut result = compact_symbol(symbol);
    for field in ["signature", "docstring", "summary"] {
        if let Some(text) = symbol[field].as_str() {
            result[field] = json!(short_text(text, DETAIL_TEXT));
        }
    }
    result
}

fn short_text(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= max {
        text.into()
    } else {
        format!("{}…", &text[..text.floor_char_boundary(max)]).into()
    }
}

fn lines(edge: &Value) -> &[Value] {
    let lines = edge["lines"].as_array().map_or(&[][..], Vec::as_slice);
    &lines[..lines.len().min(REFERENCE_LINES)]
}

fn line_count(edge: &Value) -> usize {
    edge["lines"].as_array().map_or(0, Vec::len)
}

fn compact_edge(edge: &Value) -> Value {
    json!({ "source": edge["source"], "target": edge["target"], "kind": edge["kind"], "lines": lines(edge) })
}

fn relation(edge: &Value, peer: &Value, origin: Option<&Value>) -> Value {
    json!({
        "peer": compact_symbol(peer), "origin": origin, "kind": edge["kind"],
        "lines": lines(edge), "line_count": line_count(edge),
    })
}

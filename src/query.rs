use std::collections::HashMap;

use serde_json::{Value, json};

use crate::Graph;

pub(crate) fn next_offset(offset: usize, shown: usize, total: usize) -> Option<usize> {
    let next = offset.saturating_add(shown);
    (next < total).then_some(next)
}

#[derive(Default)]
pub(crate) struct SymbolIndex {
    pub(crate) revision: u64,
    pub(crate) by_id: HashMap<String, usize>,
    search: Vec<SearchEntry>,
    pub(crate) edges: Vec<SymbolEdges>,
    pub(crate) references: Vec<IndexedEdge>,
}

struct SearchEntry {
    index: usize,
    terms: [String; 5],
}

#[derive(Default)]
pub(crate) struct SymbolEdges {
    pub(crate) incoming: Vec<usize>,
    pub(crate) outgoing: Vec<usize>,
    pub(crate) both: Vec<usize>,
}

pub(crate) struct IndexedEdge {
    pub(crate) index: usize,
    pub(crate) source: usize,
    pub(crate) target: usize,
}

impl SymbolIndex {
    pub(crate) fn build(graph: &Graph, revision: u64) -> Self {
        let mut index = Self {
            revision,
            by_id: HashMap::with_capacity(graph.symbols.len()),
            search: Vec::with_capacity(graph.symbols.len()),
            edges: Vec::with_capacity(graph.symbols.len()),
            references: Vec::with_capacity(graph.symbol_edges.len()),
        };
        for (position, symbol) in graph.symbols.iter().enumerate() {
            let id = symbol["id"].as_str().expect("symbol ID is a string");
            index.by_id.insert(id.to_owned(), position);
            index.edges.push(SymbolEdges::default());
            index.search.push(SearchEntry {
                index: position,
                terms: ["name", "qualname", "file", "id", "kind"]
                    .map(|key| symbol[key].as_str().unwrap_or_default().to_lowercase()),
            });
        }
        index.search.sort_unstable_by_key(|entry| {
            let symbol = &graph.symbols[entry.index];
            (
                symbol["file"].as_str(),
                symbol["line"].as_u64(),
                symbol["id"].as_str(),
            )
        });
        for (position, value) in graph.symbol_edges.iter().enumerate() {
            let source = value["source"].as_str().and_then(|id| index.by_id.get(id));
            let target = value["target"].as_str().and_then(|id| index.by_id.get(id));
            let (Some(&source), Some(&target)) = (source, target) else {
                continue;
            };
            let slot = index.references.len();
            index.references.push(IndexedEdge {
                index: position,
                source,
                target,
            });
            index.edges[source].outgoing.push(slot);
            index.edges[target].incoming.push(slot);
            index.edges[source].both.push(slot);
            if source != target {
                index.edges[target].both.push(slot);
            }
        }
        index
    }

    pub(crate) fn search(
        &self,
        query: &[&str],
        offset: usize,
        limit: usize,
    ) -> (usize, Vec<usize>) {
        let mut counts = [0; 3];
        let mut first: [Vec<usize>; 3] = std::array::from_fn(|_| Vec::new());
        for entry in &self.search {
            if let Some(rank) = entry.rank(query) {
                counts[rank] += 1;
                if offset == 0 && first[rank].len() < limit {
                    first[rank].push(entry.index);
                }
            }
        }
        let total = counts.iter().sum();
        if offset == 0 {
            return (total, first.into_iter().flatten().take(limit).collect());
        }

        // The counts let a later page skip whole ranks and retain only the requested rows.
        let mut remaining = offset;
        let mut page = Vec::with_capacity(limit);
        for (rank, count) in counts.into_iter().enumerate() {
            if remaining >= count {
                remaining -= count;
                continue;
            }
            page.extend(
                self.search
                    .iter()
                    .filter(|entry| entry.rank(query) == Some(rank))
                    .skip(remaining)
                    .take(limit - page.len())
                    .map(|entry| entry.index),
            );
            if page.len() == limit {
                break;
            }
            remaining = 0;
        }
        (total, page)
    }
}

impl SearchEntry {
    fn rank(&self, query: &[&str]) -> Option<usize> {
        query
            .iter()
            .try_fold(0, |best, term| Some(best.max(self.rank_term(term)?)))
    }

    fn rank_term(&self, query: &str) -> Option<usize> {
        self.terms
            .iter()
            .filter_map(|term| {
                if term == query {
                    Some(0)
                } else if term.starts_with(query) {
                    Some(1)
                } else if term.contains(query) {
                    Some(2)
                } else {
                    None
                }
            })
            .min()
    }
}

pub(crate) fn symbol_location(symbol: &Value) -> Value {
    json!({
        "id": symbol["id"], "file": symbol["file"], "name": symbol["name"],
        "qualname": symbol["qualname"], "kind": symbol["kind"],
        "line": symbol["line"], "end_line": symbol["end_line"],
    })
}

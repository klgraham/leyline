use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::Serialize;
use serde_json::{Value, json};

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
    by_file: BTreeMap<&'a str, Vec<Symbol<'a>>>,
}

impl<'a> Symbols<'a> {
    pub(super) fn new(records: &'a [Value]) -> Self {
        let mut index = Self {
            by_file: BTreeMap::new(),
        };
        for value in records {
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
            if !value["parent"].is_null() {
                index.by_file.entry(symbol.file).or_default().push(symbol);
            }
        }
        index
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

pub(super) fn go_edges(records: &[Value]) -> GoEdges<'_> {
    records
        .iter()
        .map(|v| {
            (
                (field(v, "source"), field(v, "target"), field(v, "kind")),
                v["lines"].as_array().unwrap().as_slice(),
            )
        })
        .collect()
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

pub(super) struct Node {
    pub(super) id: String,
    pub(super) distance: usize,
}
pub(super) struct Reach {
    nodes: Vec<Node>,
    parents: HashMap<String, Value>,
    depth_limited: bool,
}
impl Reach {
    pub(super) fn traverse(
        db: &rusqlite::Connection,
        seeds: &BTreeSet<String>,
        max_depth: usize,
        symbols: bool,
    ) -> anyhow::Result<Self> {
        let sql = if symbols {
            "SELECT a.id,a.file,b.file,r.kind,r.n,(SELECT json_group_array(line) FROM (SELECT line FROM sites WHERE edge=r.key ORDER BY ord LIMIT 20))
             FROM symbols b JOIN refs r ON r.dst=b.key JOIN symbols a ON a.key=r.src WHERE b.id=? ORDER BY a.id,r.kind"
        } else {
            "SELECT src,src,dst,'imports',json_array_length(data,'$.lines'),(SELECT json_group_array(value) FROM (SELECT value FROM json_each(data,'$.lines') LIMIT 20)) FROM imports WHERE dst=? ORDER BY src"
        };
        let mut stmt = db.prepare_cached(sql)?;
        let mut queue: VecDeque<_> = seeds
            .iter()
            .map(|id| Node {
                id: id.clone(),
                distance: 0,
            })
            .collect();
        let mut nodes = Vec::new();
        let mut parents = HashMap::new();
        let mut depth_limited = false;
        while let Some(node) = queue.pop_front() {
            let mut rows = stmt.query([&node.id])?;
            while let Some(row) = rows.next()? {
                let source = row.get_ref(0)?.as_str()?;
                if seeds.contains(source) || parents.contains_key(source) {
                    continue;
                }
                if node.distance == max_depth {
                    depth_limited = true;
                    break;
                }
                parents.insert(source.to_owned(),json!({"source":source,"target":node.id,"source_file":row.get_ref(1)?.as_str()?,"target_file":row.get_ref(2)?.as_str()?,"kind":row.get_ref(3)?.as_str()?,"line_count":row.get::<_,usize>(4)?,"lines":row.get::<_,Value>(5)?}));
                queue.push_back(Node {
                    id: source.to_owned(),
                    distance: node.distance + 1,
                });
            }
            if node.distance > 0 {
                nodes.push(node);
            }
        }
        Ok(Self {
            nodes,
            parents,
            depth_limited,
        })
    }
    pub(super) fn dependents(&self) -> &[Node] {
        &self.nodes
    }
    pub(super) fn depth_limited(&self) -> bool {
        self.depth_limited
    }
    pub(super) fn witness<'a>(&'a self, mut id: &'a str) -> Vec<&'a Value> {
        let mut result = Vec::new();
        while let Some(edge) = self.parents.get(id) {
            result.push(edge);
            id = edge["target"].as_str().unwrap();
        }
        result
    }
}

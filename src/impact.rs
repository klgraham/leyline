mod attributes;
mod git;
mod index;
mod trace;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use similar::{Algorithm, DiffTag, TextDiff};

use crate::repository::{build_graph, is_go_manifest};
use crate::source::{Language, Parsers};
use crate::{Graph, Repository, SourceFile, sha256};
use git::{Entries, Entry, Mode};
use trace::{Reach, Symbols};

pub const DEFAULT_BASE: &str = "HEAD";
pub const DEFAULT_DEPTH: usize = 3;
pub const MAX_DEPTH: usize = 10;
pub const DEFAULT_REPORT_LIMIT: usize = 200;
pub const MAX_REPORT_LIMIT: usize = 1000;

const RANGE_LIMIT: usize = 100;
const LINE_DIFF_BUDGET: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct ImpactCache {
    base: Option<BaseSnapshot>,
    worktree: git::WorkingCache,
    report: Option<CachedReport>,
}

struct BaseSnapshot {
    commit: String,
    entries: Entries,
    historical: Option<Historical>,
}

#[derive(Default)]
struct Historical {
    sources: BTreeMap<String, HistoricalSource>,
    manifests: BTreeMap<String, String>,
    graph: Graph,
}

struct HistoricalSource {
    text: Arc<str>,
    incomplete: bool,
}

struct CachedReport {
    base: String,
    worktree: Entries,
    graph_revision: u64,
    index_generation: u64,
    max_depth: usize,
    page: Page,
    value: Value,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChangeKind {
    Added,
    Deleted,
    Modified,
    Renamed,
}

#[derive(Clone, Copy)]
struct ChangedFile<'a> {
    before: Option<&'a str>,
    after: Option<&'a str>,
    kind: ChangeKind,
}

#[derive(Clone, Copy, Serialize)]
struct LineRange {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Page {
    offset: usize,
    limit: usize,
}

struct ReportItems {
    values: Vec<Value>,
    count: usize,
    page: Page,
}

impl ReportItems {
    fn new(page: Page) -> Self {
        Self {
            values: Vec::new(),
            count: 0,
            page,
        }
    }

    fn push(&mut self, value: impl FnOnce() -> Value) {
        self.count += 1;
        if self.count > self.page.offset && self.values.len() < self.page.limit {
            self.values.push(value());
        }
    }

    fn omitted(&self) -> usize {
        self.count - self.values.len()
    }

    fn pagination(&self) -> Value {
        let end = self.page.offset.saturating_add(self.values.len());
        json!({
            "offset": self.page.offset,
            "limit": self.page.limit,
            "total": self.count,
            "returned": self.values.len(),
            "next_offset": (end < self.count).then_some(end),
        })
    }
}

/// Compare the final working-tree contents, including visible untracked files, to a Git commit.
/// Witnesses use source line numbers from the snapshot in which each edge was resolved.
pub fn analyze(repository: &mut Repository, base: &str, max_depth: usize) -> io::Result<Value> {
    analyze_page(repository, base, max_depth, 0, DEFAULT_REPORT_LIMIT)
}

/// Apply the same offset and limit independently to each result section.
pub fn analyze_page(
    repository: &mut Repository,
    base: &str,
    max_depth: usize,
    offset: usize,
    limit: usize,
) -> io::Result<Value> {
    if max_depth > MAX_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("impact depth must be at most {MAX_DEPTH}"),
        ));
    }
    if !(1..=MAX_REPORT_LIMIT).contains(&limit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("impact limit must be between 1 and {MAX_REPORT_LIMIT}"),
        ));
    }

    let commit = git::resolve_base(repository, base)?;
    let mut cache = std::mem::take(&mut repository.impact_cache);
    let result = analyze_snapshots(
        repository,
        base,
        &commit,
        max_depth,
        Page { offset, limit },
        &mut cache,
    );
    repository.impact_cache = cache;
    result
}

fn analyze_snapshots(
    repository: &mut Repository,
    base: &str,
    commit: &str,
    max_depth: usize,
    page: Page,
    cache: &mut ImpactCache,
) -> io::Result<Value> {
    if cache
        .base
        .as_ref()
        .is_none_or(|snapshot| snapshot.commit != commit)
    {
        cache.report = None;
        cache.base = Some(BaseSnapshot {
            commit: commit.to_owned(),
            entries: git::base_entries(repository, commit)?,
            historical: None,
        });
    }
    let snapshot = cache.base.as_mut().expect("base snapshot was initialized");
    let baseline = &snapshot.entries;
    let worktree = git::working_entries(
        repository,
        baseline,
        commit.len() == 64,
        &mut cache.worktree,
    )?;
    let graph_revision = repository.revision();
    let index_generation = cache.worktree.index.generation;
    if let Some(report) = &cache.report
        && report.base == base
        && report.worktree == worktree
        && report.graph_revision == graph_revision
        && report.index_generation == index_generation
        && report.max_depth == max_depth
        && report.page == page
    {
        return Ok(report.value.clone());
    }
    let mut uncertainty = ReportItems::new(page);
    if baseline.skipped_paths != 0 || worktree.skipped_paths != 0 {
        uncertainty.push(|| {
            json!({
                "kind": "skipped_paths",
                "base_count": baseline.skipped_paths,
                "worktree_count": worktree.skipped_paths,
                "message": "Paths outside the UTF-8 relative path model were skipped."
            })
        });
    }
    let changed = changed_files(repository, commit, baseline, &worktree, &mut uncertainty)?;
    let (go_manifest_changed, needs_work_graph) = {
        let mut regular_changes = changed.iter().flat_map(|change| {
            [(change.before, baseline), (change.after, &worktree)]
                .into_iter()
                .filter_map(|(path, entries)| {
                    path.filter(|path| entries.paths[*path].mode.regular())
                })
        });
        let go_manifest_changed = regular_changes.clone().any(is_go_manifest);
        let source_changed = regular_changes.any(|path| Language::for_path(path).is_some());
        (go_manifest_changed, go_manifest_changed || source_changed)
    };
    if needs_work_graph {
        repository.scan()?;
    }
    if worktree
        .paths
        .values()
        .chain(baseline.paths.values())
        .any(|entry| entry.mode == Mode::Gitlink)
    {
        uncertainty.push(|| json!({
            "kind": "submodules",
            "message": "Submodule changes are compared by the index's recorded commit. Submodule working trees are outside the analysis."
        }));
    }
    if worktree.sparse_paths != 0 {
        uncertainty.push(|| json!({
            "kind": "sparse_worktree",
            "count": worktree.sparse_paths,
            "message": "Paths excluded from the sparse working tree are compared by index entry. Their working-tree definitions and references are unavailable."
        }));
    }
    if worktree.transformed_paths != 0 {
        uncertainty.push(|| json!({
            "kind": "git_content_transforms",
            "count": worktree.transformed_paths,
            "message": "Source is compared as stored in the working tree when Git filters, encoding conversions, or ident expansion apply. Git transformations are not run. Transformed non-source files may use the index's recorded blob."
        }));
    }

    let mut files = ReportItems::new(page);
    let mut symbols = ReportItems::new(page);
    let mut direct = ReportItems::new(page);
    let mut transitive = ReportItems::new(page);
    let mut file_dependents = ReportItems::new(page);
    let mut resolutions = ReportItems::new(page);

    if !changed.is_empty() {
        uncertainty.push(|| json!({
            "kind": "static_resolution",
            "message": "Static analysis can miss dynamically selected calls and imports, references outside the repository, and dependencies handled by a language build system."
        }));
        let historical_needed = go_manifest_changed
            || changed.iter().any(|change| {
                change.before.is_some_and(|path| {
                    Language::for_path(path).is_some() && baseline.paths[path].mode.regular()
                })
            });
        if historical_needed && snapshot.historical.is_none() {
            snapshot.historical = Some(historical_snapshot(repository, baseline, &worktree)?);
        }
        let empty = Historical::default();
        let Historical {
            sources: base_files,
            manifests: base_manifests,
            graph: base_graph,
        } = if historical_needed {
            snapshot.historical.as_ref().unwrap_or(&empty)
        } else {
            &empty
        };
        let work_graph = if needs_work_graph {
            repository.graph()
        } else {
            &empty.graph
        };
        let base_symbols = Symbols::new(base_graph);
        let work_symbols = Symbols::new(work_graph);
        let mut base_seeds = BTreeSet::new();
        let mut work_seeds = BTreeSet::new();
        let mut base_paths = BTreeSet::new();
        let mut work_paths = BTreeSet::new();
        if go_manifest_changed {
            let comparable = |path: &str| {
                baseline
                    .paths
                    .get(path)
                    .zip(worktree.paths.get(path))
                    .is_some_and(|(old, new)| {
                        old.oid == new.oid && old.mode.regular() && new.mode.regular()
                    })
            };
            let before = trace::go_edges(base_graph, &base_symbols, comparable);
            let after = trace::go_edges(work_graph, &work_symbols, comparable);
            for ((source, kind, line), targets) in trace::changed_resolutions(&before, &after) {
                if let Some(owner) = base_symbols.get(source) {
                    base_seeds.insert(source);
                    base_paths.insert(owner.file);
                }
                if let Some(owner) = work_symbols.get(source) {
                    work_seeds.insert(source);
                    work_paths.insert(owner.file);
                }
                resolutions.push(|| {
                    const TARGET_LIMIT: usize = 20;
                    let before = targets
                        .before
                        .iter()
                        .take(TARGET_LIMIT)
                        .filter_map(|target| base_symbols.get(target))
                        .collect::<Vec<_>>();
                    let after = targets
                        .after
                        .iter()
                        .take(TARGET_LIMIT)
                        .filter_map(|target| work_symbols.get(target))
                        .collect::<Vec<_>>();
                    json!({
                        "owner": work_symbols.get(source).or_else(|| base_symbols.get(source)),
                        "kind": kind,
                        "line": line,
                        "before": before,
                        "after": after,
                        "before_count": targets.before.len(),
                        "after_count": targets.after.len(),
                    })
                });
            }
        }
        for change in changed {
            let manifest = change.before.is_some_and(is_go_manifest)
                || change.after.is_some_and(is_go_manifest);
            let old_source = change.before.and_then(|path| base_files.get(path));
            let new_source = change.after.and_then(|path| repository.files.get(path));
            let old_text = old_source.map(|source| source.text.as_ref()).or_else(|| {
                change
                    .before
                    .and_then(|path| base_manifests.get(path))
                    .map(String::as_str)
            });
            let new_text = new_source.map(|source| source.text.as_ref()).or_else(|| {
                change
                    .after
                    .and_then(|path| repository.go_manifests.get(path))
                    .map(String::as_str)
            });
            let (old_ranges, new_ranges, diff_limited) =
                changed_lines(old_text.unwrap_or_default(), new_text.unwrap_or_default());
            let (old_symbols, old_unowned) = base_symbols.touched(change.before, &old_ranges);
            let (new_symbols, new_unowned) = work_symbols.touched(change.after, &new_ranges);
            let renamed = matches!(change.kind, ChangeKind::Renamed);
            let result = trace::changed_symbols(
                base_symbols.in_file(change.before),
                work_symbols.in_file(change.after),
                &old_symbols,
                &new_symbols,
                renamed,
                old_source.is_some_and(|source| source.incomplete),
                new_source.is_some_and(|source| !source.parsed()),
            );
            for entry in result {
                base_seeds.extend(entry.before.map(|symbol| symbol.id));
                work_seeds.extend(entry.after.map(|symbol| symbol.id));
                symbols.push(|| json!(entry));
            }

            base_paths.extend(change.before);
            work_paths.extend(change.after);
            if diff_limited {
                uncertainty.push(|| json!({
                    "kind": "line_diff_budget",
                    "before": change.before,
                    "after": change.after,
                    "message": "The bounded line diff may have grouped adjacent changes. Some changed declaration ranges can be approximate."
                }));
            }
            let unsupported = old_source.is_none() && new_source.is_none();
            let outside_nodes = old_unowned || new_unowned;
            if unsupported && !manifest {
                uncertainty.push(|| {
                    json!({
                        "kind": "unsupported_file",
                        "before": change.before,
                        "after": change.after,
                        "message": "Source analysis cannot map this file change to declarations."
                    })
                });
            } else if !manifest
                && (outside_nodes || (!renamed && old_ranges.is_empty() && new_ranges.is_empty()))
            {
                uncertainty.push(|| {
                    json!({
                        "kind": "file_scope_change",
                        "before": change.before,
                        "after": change.after,
                        "message": "Some changes could only be attributed to the file."
                    })
                });
            }
            files.push(|| {
                json!({
                    "status": change.kind,
                    "before": change.before,
                    "after": change.after,
                    "base_ranges": &old_ranges[..old_ranges.len().min(RANGE_LIMIT)],
                    "worktree_ranges": &new_ranges[..new_ranges.len().min(RANGE_LIMIT)],
                    "base_range_count": old_ranges.len(),
                    "worktree_range_count": new_ranges.len(),
                })
            });
        }

        for (snapshot, graph, ids, seeds, paths) in [
            (
                "worktree",
                work_graph,
                &work_symbols,
                &work_seeds,
                &work_paths,
            ),
            ("base", base_graph, &base_symbols, &base_seeds, &base_paths),
        ] {
            for node in &graph.nodes {
                if let Some(error) = node["parse_error"].as_str() {
                    uncertainty.push(|| {
                        json!({
                            "kind": "parse_error",
                            "snapshot": snapshot,
                            "file": node["id"],
                            "message": error,
                        })
                    });
                }
            }

            let symbol_reach = Reach::symbols(graph, seeds, max_depth);
            if symbol_reach.depth_limited() {
                uncertainty.push(|| {
                    json!({
                        "kind": "depth_limit", "scope": "symbols", "snapshot": snapshot
                    })
                });
            }
            for dependent in symbol_reach.dependents() {
                let section = if dependent.distance == 1 {
                    &mut direct
                } else {
                    &mut transitive
                };
                section.push(|| {
                    json!({
                        "snapshot": snapshot,
                        "symbol": ids.get(dependent.id),
                        "distance": dependent.distance,
                        "witness": symbol_reach.witness(dependent.id, Some(ids)),
                    })
                });
            }

            let file_reach = Reach::files(graph, paths, max_depth);
            if file_reach.depth_limited() {
                uncertainty.push(|| {
                    json!({
                        "kind": "depth_limit", "scope": "files", "snapshot": snapshot
                    })
                });
            }
            for dependent in file_reach.dependents() {
                file_dependents.push(|| {
                    json!({
                        "snapshot": snapshot,
                        "file": dependent.id,
                        "distance": dependent.distance,
                        "witness": file_reach.witness(dependent.id, None),
                    })
                });
            }
        }
    }

    let value = json!({
        "schema_version": 1,
        "base": base,
        "base_commit": commit,
        "target": "worktree",
        "max_depth": max_depth,
        "pagination": {
            "changed_files": files.pagination(),
            "changed_symbols": symbols.pagination(),
            "resolution_changes": resolutions.pagination(),
            "direct_dependents": direct.pagination(),
            "transitive_dependents": transitive.pagination(),
            "file_dependents": file_dependents.pagination(),
            "uncertainties": uncertainty.pagination(),
        },
        "omitted": {
            "changed_files": files.omitted(),
            "changed_symbols": symbols.omitted(),
            "resolution_changes": resolutions.omitted(),
            "direct_dependents": direct.omitted(),
            "transitive_dependents": transitive.omitted(),
            "file_dependents": file_dependents.omitted(),
            "uncertainties": uncertainty.omitted(),
        },
        "changed_files": files.values,
        "changed_symbols": symbols.values,
        "resolution_changes": resolutions.values,
        "direct_dependents": direct.values,
        "transitive_dependents": transitive.values,
        "file_dependents": file_dependents.values,
        "uncertainties": uncertainty.values,
    });
    cache.report = Some(CachedReport {
        base: base.to_owned(),
        worktree,
        graph_revision: repository.revision(),
        index_generation,
        max_depth,
        page,
        value: value.clone(),
    });
    Ok(value)
}

fn changed_files<'a>(
    repository: &Repository,
    commit: &str,
    base: &'a Entries,
    worktree: &'a Entries,
    uncertainty: &mut ReportItems,
) -> io::Result<Vec<ChangedFile<'a>>> {
    let mut result = Vec::new();
    let mut removed = BTreeMap::new();
    let mut added = BTreeMap::new();
    for (path, entry) in &base.paths {
        match worktree.paths.get(path) {
            Some(after) if after != entry => result.push(ChangedFile {
                before: Some(path),
                after: Some(path),
                kind: ChangeKind::Modified,
            }),
            None => {
                removed.insert(path.as_str(), entry);
            }
            _ => {}
        }
    }
    for (path, entry) in &worktree.paths {
        if !base.paths.contains_key(path) {
            added.insert(path.as_str(), entry);
        }
    }

    let old_exact = unique_entries(&removed);
    let new_exact = unique_entries(&added);
    for (entry, before) in old_exact {
        if let (Some(before), Some(Some(after))) = (before, new_exact.get(entry)) {
            result.push(ChangedFile {
                before: Some(before),
                after: Some(after),
                kind: ChangeKind::Renamed,
            });
            removed.remove(before);
            added.remove(after);
        }
    }

    if !removed.is_empty() && !added.is_empty() {
        for (before, after) in git::index_renames(repository, commit)? {
            if let (Some((&old, _)), Some((&new, _))) = (
                removed.get_key_value(before.as_str()),
                added.get_key_value(after.as_str()),
            ) {
                result.push(ChangedFile {
                    before: Some(old),
                    after: Some(new),
                    kind: ChangeKind::Renamed,
                });
                removed.remove(old);
                added.remove(new);
            }
        }
        if !removed.is_empty() && !added.is_empty() {
            uncertainty.push(|| json!({
                "kind": "rename_detection",
                "message": "Edited or ambiguous working-tree moves may appear as separate deletions and additions."
            }));
        }
    }

    result.extend(removed.into_keys().map(|before| ChangedFile {
        before: Some(before),
        after: None,
        kind: ChangeKind::Deleted,
    }));
    result.extend(added.into_keys().map(|after| ChangedFile {
        before: None,
        after: Some(after),
        kind: ChangeKind::Added,
    }));
    result.sort_by_key(|entry| entry.after.or(entry.before));
    Ok(result)
}

fn unique_entries<'a>(
    paths: &BTreeMap<&'a str, &'a Entry>,
) -> BTreeMap<&'a Entry, Option<&'a str>> {
    let mut entries = BTreeMap::new();
    for (&path, &entry) in paths {
        if entry.mode == Mode::Gitlink || entry.mode == Mode::Other {
            continue;
        }
        entries
            .entry(entry)
            .and_modify(|old| *old = None)
            .or_insert(Some(path));
    }
    entries
}

fn historical_snapshot(
    repository: &Repository,
    entries: &Entries,
    worktree: &Entries,
) -> io::Result<Historical> {
    let mut files = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    let mut parsers = Parsers::new();
    let mut reader = None;
    for (path, entry) in &entries.paths {
        if !entry.mode.regular() {
            continue;
        }
        if let Some(language) = Language::for_path(path) {
            let current = repository.files.get(path).filter(|source| {
                source.decoded_equals_input && worktree.paths.get(path) == Some(entry)
            });
            let reusable = current
                .map(|source| reusable_source(source, entry))
                .transpose()?
                .flatten();
            let source = match reusable {
                Some(source) => source,
                None => {
                    let bytes = read_blob(&mut reader, repository, &entry.oid)?;
                    parsers.parse(language, &bytes, sha256(&bytes))
                }
            };
            files.insert(path.clone(), source);
        } else if is_go_manifest(path) {
            let bytes = read_blob(&mut reader, repository, &entry.oid)?;
            manifests.insert(path.clone(), String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    let graph = build_graph(&files, &repository.roots, &manifests);
    let sources = files
        .into_iter()
        .map(|(path, source)| {
            let incomplete = !source.parsed();
            (
                path,
                HistoricalSource {
                    text: source.text,
                    incomplete,
                },
            )
        })
        .collect();
    Ok(Historical {
        sources,
        manifests,
        graph,
    })
}

fn reusable_source(source: &SourceFile, entry: &Entry) -> io::Result<Option<SourceFile>> {
    // A stat-matching Git index entry can have canonicalized or filtered bytes.
    // Verify actual blob identity before reusing the parser's existing syntax tree.
    let original = source
        .decoded_source()
        .expect("successful initial decoding");
    let uses_sha256 = entry.oid.len() == 64;
    let original_bytes = original.as_bytes();
    if git::blob_hash(original_bytes, original_bytes.len() as u64, uses_sha256)? == entry.oid {
        return Ok(Some(source.clone()));
    }
    let normalized_bytes = source.text.as_bytes();
    if original_bytes.len() != normalized_bytes.len()
        && git::blob_hash(normalized_bytes, normalized_bytes.len() as u64, uses_sha256)?
            == entry.oid
    {
        let mut historical = source.clone();
        historical.sha256 = sha256(normalized_bytes);
        historical.source = crate::source::SourceText::SameAsParsed;
        return Ok(Some(historical));
    }
    Ok(None)
}

fn read_blob(
    reader: &mut Option<git::BlobReader>,
    repository: &Repository,
    oid: &str,
) -> io::Result<Vec<u8>> {
    if reader.is_none() {
        *reader = Some(git::BlobReader::new(repository)?);
    }
    reader.as_mut().expect("reader was initialized").read(oid)
}

fn changed_lines(before: &str, after: &str) -> (Vec<LineRange>, Vec<LineRange>, bool) {
    if before == after {
        return (Vec::new(), Vec::new(), false);
    }
    let started = Instant::now();
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Patience)
        .timeout(LINE_DIFF_BUDGET)
        .diff_lines(before, after);
    let diff_limited = started.elapsed() >= LINE_DIFF_BUDGET;
    let mut old = Vec::new();
    let mut new = Vec::new();
    for op in diff.ops().iter().filter(|op| op.tag() != DiffTag::Equal) {
        for (ranges, range) in [(&mut old, op.old_range()), (&mut new, op.new_range())] {
            if !range.is_empty() {
                ranges.push(LineRange {
                    start: range.start + 1,
                    end: range.end,
                });
            }
        }
    }
    (old, new, diff_limited)
}

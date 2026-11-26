mod attributes;
mod git;
pub(crate) use git::blob_hash;
mod index;
mod trace;

use crate::storage::{self, Index};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use similar::{Algorithm, DiffTag, TextDiff};

use crate::Repository;
use crate::repository::is_go_manifest;
use crate::source::{Language, Parsers};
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
    historical: Option<Index>,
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

    fn wants_next(&self) -> bool {
        self.count >= self.page.offset && self.values.len() < self.page.limit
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
    result.map_err(io::Error::other)
}

fn analyze_snapshots(
    repository: &mut Repository,
    base: &str,
    commit: &str,
    max_depth: usize,
    page: Page,
    cache: &mut ImpactCache,
) -> anyhow::Result<Value> {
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
            snapshot.historical = Some(historical_snapshot(repository, baseline, commit)?);
        }
        let current = repository.snapshot();
        let work_db = current
            .index
            .as_ref()
            .filter(|_| needs_work_graph)
            .map(Index::read);
        let base_db = snapshot
            .historical
            .as_ref()
            .filter(|_| historical_needed)
            .map(Index::read);
        let mut base_seeds = BTreeSet::new();
        let mut work_seeds = BTreeSet::new();
        let mut base_paths = BTreeSet::new();
        let mut work_paths = BTreeSet::new();
        if go_manifest_changed {
            let base = base_db.as_deref().expect("manifest base");
            let work = work_db.as_deref().expect("manifest worktree");
            for (path, old) in &baseline.paths {
                if !path.ends_with(".go")
                    || !worktree.paths.get(path).is_some_and(|new| {
                        old.oid == new.oid && new.mode.regular() && old.mode.regular()
                    })
                {
                    continue;
                }
                let edges = |db: &Connection| {
                    storage::values(
                        db,
                        "SELECT json_object('source',a.id,'target',b.id,'kind',r.kind,'lines',json((SELECT json_group_array(line ORDER BY ord) FROM sites WHERE edge=r.key))) FROM symbols a JOIN refs r ON r.src=a.key JOIN symbols b ON b.key=r.dst WHERE a.file=?",
                        [path],
                    )
                };
                let before = edges(base)?;
                let after = edges(work)?;
                for ((source, kind, line), targets) in
                    trace::changed_resolutions(&trace::go_edges(&before), &trace::go_edges(&after))
                {
                    let old_owner = location(base, source)?;
                    let new_owner = location(work, source)?;
                    if old_owner.is_some() {
                        base_seeds.insert(source.to_owned());
                        base_paths.insert(path.clone());
                    }
                    if new_owner.is_some() {
                        work_seeds.insert(source.to_owned());
                        work_paths.insert(path.clone());
                    }
                    if resolutions.wants_next() {
                        let lookup =
                            |db: &Connection, targets: &[&str]| -> anyhow::Result<Vec<Value>> {
                                targets
                                    .iter()
                                    .take(20)
                                    .map(|id| location(db, id))
                                    .collect::<anyhow::Result<Vec<_>>>()
                                    .map(|v| v.into_iter().flatten().collect())
                            };
                        let before = lookup(base, &targets.before)?;
                        let after = lookup(work, &targets.after)?;
                        resolutions.push(||json!({"owner":new_owner.or(old_owner),"kind":kind,"line":line,"before":before,"after":after,"before_count":targets.before.len(),"after_count":targets.after.len()}));
                    } else {
                        resolutions.count += 1;
                    }
                }
            }
        }
        for change in changed {
            let manifest = change.before.is_some_and(is_go_manifest)
                || change.after.is_some_and(is_go_manifest);
            let fetch = |db: Option<&Connection>,
                         path: Option<&str>|
             -> anyhow::Result<Option<(String, bool)>> {
                match db.zip(path) {
                    Some((db, path)) => storage::source_text(db, path),
                    None => Ok(None),
                }
            };
            let old_source = fetch(base_db.as_deref(), change.before)?;
            let new_source = fetch(work_db.as_deref(), change.after)?;
            let old_text = old_source.as_ref().map(|s| s.0.as_str());
            let new_text = new_source.as_ref().map(|s| s.0.as_str());
            let declarations =
                |db: Option<&Connection>, path: Option<&str>| -> rusqlite::Result<Vec<Value>> {
                    match db.zip(path) {
                        Some((db, path)) => storage::values(
                            db,
                            "SELECT data FROM symbols WHERE file=? ORDER BY key",
                            [path],
                        ),
                        None => Ok(Vec::new()),
                    }
                };
            let before = declarations(base_db.as_deref(), change.before)?;
            let after = declarations(work_db.as_deref(), change.after)?;
            let base_symbols = Symbols::new(&before);
            let work_symbols = Symbols::new(&after);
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
                old_source.as_ref().is_some_and(|s| s.1),
                new_source.as_ref().is_some_and(|s| s.1),
            );
            for entry in result {
                base_seeds.extend(entry.before.map(|symbol| symbol.id.to_owned()));
                work_seeds.extend(entry.after.map(|symbol| symbol.id.to_owned()));
                symbols.push(|| json!(entry));
            }

            base_paths.extend(change.before.map(str::to_owned));
            work_paths.extend(change.after.map(str::to_owned));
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

        for (snapshot, db, seeds, paths) in [
            ("worktree", work_db.as_deref(), &work_seeds, &work_paths),
            ("base", base_db.as_deref(), &base_seeds, &base_paths),
        ] {
            let Some(db) = db else { continue };
            let mut stmt=db.prepare("SELECT path,error FROM inputs JOIN contents USING(digest,lang) WHERE error IS NOT NULL ORDER BY path")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let path = r.get_ref(0)?.as_str()?;
                let error = r.get_ref(1)?.as_str()?;
                uncertainty.push(||json!({"kind":"parse_error","snapshot":snapshot,"file":path,"message":error}));
            }
            let symbol_reach = Reach::traverse(db, seeds, max_depth, true)?;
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
                if !section.wants_next() {
                    section.count += 1;
                    continue;
                }
                let symbol = location(db, &dependent.id)?;
                section.push(|| {
                    json!({
                        "snapshot": snapshot,
                        "symbol": symbol,
                        "distance": dependent.distance,
                        "witness": symbol_reach.witness(&dependent.id),
                    })
                });
            }

            let file_reach = Reach::traverse(db, paths, max_depth, false)?;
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
                        "witness": file_reach.witness(&dependent.id),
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

fn location(db: &Connection, id: &str) -> anyhow::Result<Option<Value>> {
    Ok(
        storage::value(db, "SELECT data FROM symbols WHERE id=?", [id])?
            .as_ref()
            .map(crate::query::symbol_location),
    )
}

/// Resolve a single changed declaration independently of other changed seeds.
pub(crate) fn symbol_dependents(
    db: &Connection,
    id: &str,
    offset: usize,
    limit: usize,
) -> anyhow::Result<Value> {
    let reach = Reach::traverse(db, &BTreeSet::from([id.to_owned()]), DEFAULT_DEPTH, true)?;
    let matches = reach.dependents();
    let items = matches
        .iter()
        .skip(offset)
        .take(limit)
        .map(
            |node| json!({"id":node.id,"distance":node.distance,"witness":reach.witness(&node.id)}),
        )
        .collect::<Vec<_>>();
    Ok(
        json!({"items":items,"offset":offset,"total":matches.len(),"page_size":limit,
        "next_offset":crate::query::next_offset(offset,items.len(),matches.len()),"depth_limited":reach.depth_limited()}),
    )
}

pub(crate) fn base_index(repository: &Repository, commit: &str) -> anyhow::Result<Index> {
    if let Some(base) = &repository.impact_cache.base
        && base.commit == commit
        && let Some(index) = &base.historical
    {
        return Ok(index.clone());
    }
    // A bookmarked base pane can be reopened after HEAD moves or the server restarts.
    let entries = git::base_entries(repository, commit)?;
    historical_snapshot(repository, &entries, commit)
}

fn historical_snapshot(
    repository: &Repository,
    entries: &Entries,
    commit: &str,
) -> anyhow::Result<Index> {
    // If the user clears the worktree database, its old base indexes no longer
    // have a content catalog. A new catalog gets its own immutable base files.
    let catalog: String = repository.snapshot().db().query_row(
        "SELECT token FROM catalog WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let path = repository
        .index_path
        .with_extension(format!("{catalog}.{commit}.sqlite3"));
    let mut db = storage::writer(&path)?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if storage::count(&tx, "SELECT count(*) FROM publication", [])? == 0 {
        // Commit shared immutable content before publishing any references to it in the base file.
        let mut catalog = storage::writer(&repository.index_path)?;
        let content =
            catalog.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut reader = None;
        let mut parsers = Parsers::new();
        for (name, entry) in &entries.paths {
            if !entry.mode.regular()
                || (Language::for_path(name).is_none() && !is_go_manifest(name))
            {
                continue;
            }
            let lang = Language::for_path(name).map_or("manifest", Language::name);
            let sql = if entry.oid.len() == 64 {
                "SELECT digest FROM contents WHERE oid256=? AND lang=?"
            } else {
                "SELECT digest FROM contents WHERE oid1=? AND lang=?"
            };
            let existing: Option<String> = content
                .prepare_cached(sql)?
                .query_row(params![entry.oid, lang], |r| r.get(0))
                .optional()?;
            let digest = if let Some(d) = existing {
                d
            } else {
                let bytes = read_blob(&mut reader, repository, &entry.oid)?;
                storage::store_content(&content, name, &bytes, &mut parsers)?
            };
            content
                .prepare_cached("INSERT OR IGNORE INTO base_versions VALUES(?,?)")?
                .execute(params![digest, lang])?;
            tx.prepare_cached("INSERT INTO inputs VALUES(?,?,?,x'')")?
                .execute(params![name, digest, lang])?;
        }
        content.commit()?;
        storage::attach_sources(&tx, &repository.index_path)?;
        storage::resolve(&tx, &repository.roots)?;
        tx.execute(
            "INSERT INTO publication VALUES(1,'',?)",
            [serde_json::to_string(
                &crate::repository::Changes::default(),
            )?],
        )?;
    }
    tx.commit()?;
    Ok(Index::pin(&path, Some(&repository.index_path))?.0)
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

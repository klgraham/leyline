use super::*;
use crate::Graph;
use crate::storage::{put_edge, put_node, put_symbol};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
struct Target {
    key: i64,
    module: i64,
    function: bool,
    ty: bool,
}

#[derive(Serialize, Deserialize, Default, PartialEq, Eq)]
struct Exports {
    regular: HashMap<String, Option<Target>>,
    tests: HashMap<String, Option<Target>>,
    initializers: Vec<i64>,
}
impl Exports {
    fn find(&self, name: &str, test: bool) -> Option<Target> {
        match (
            self.regular.get(name),
            test.then(|| self.tests.get(name)).flatten(),
        ) {
            (Some(v), None) | (None, Some(v)) => *v,
            _ => None,
        }
    }
}

/// Return false when an edit changes package exports or declaration identity and
/// requires a repository-wide resolution pass. The caller owns the transaction.
pub(crate) fn update_go(
    db: &Connection,
    manifests: &BTreeMap<String, String>,
    edits: &[String],
) -> Result<bool> {
    let dirs = directory_files(db, Some(edits))?;
    if !declare_go(db, &dirs, true)? {
        return Ok(false);
    }
    resolve_go(db, manifests, dirs, Some(edits))?;
    Ok(true)
}

type Directories = BTreeMap<String, Vec<String>>;

pub(crate) fn directory_files(db: &Connection, edits: Option<&[String]>) -> Result<Directories> {
    let changed_dirs = edits.map(|paths| paths.iter().map(|p| dir(p)).collect::<HashSet<_>>());
    let mut dirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut paths = db.prepare("SELECT path FROM inputs WHERE lang='go' ORDER BY path")?;
    for path in paths.query_map([], |r| r.get::<_, String>(0))? {
        let path = path?;
        if changed_dirs
            .as_ref()
            .is_some_and(|dirs| !dirs.contains(dir(&path)))
        {
            continue;
        }
        dirs.entry(dir(&path).to_owned()).or_default().push(path);
    }
    Ok(dirs)
}

pub(crate) fn declare_go(db: &Connection, dirs: &Directories, incremental: bool) -> Result<bool> {
    for (directory, paths) in dirs {
        if !declare_directory(db, directory, paths, incremental)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn resolve_go(
    db: &Connection,
    manifests: &BTreeMap<String, String>,
    dirs: Directories,
    edits: Option<&[String]>,
) -> Result<()> {
    let modules = Modules::new(manifests);
    for (directory, paths) in dirs {
        resolve_directory(db, &modules, &directory, paths, edits)?;
    }
    Ok(())
}

fn declare_directory(
    db: &Connection,
    directory: &str,
    paths: &[String],
    incremental: bool,
) -> Result<bool> {
    let mut files = BTreeMap::new();
    for path in paths {
        files.insert(path.clone(), crate::storage::load_go(db, path)?);
    }
    let mut output = Output::default();
    let mut nodes = Vec::new();
    let mut parsed = Vec::new();
    let mut packages = Vec::new();
    let mut names = HashMap::new();
    for (path, file) in &files {
        let owner = file.go.as_ref().map(|facts| {
            let f = ParsedFile::new(path, &file.text, facts, &mut output);
            if let Some(name) = &facts.package {
                let package = *names.entry(f.text(name)).or_insert_with(|| {
                    packages.push(Package::default());
                    packages.len() - 1
                });
                packages[package].files.push(parsed.len());
            }
            parsed.push(f);
            f.owner
        });
        nodes.push((path.as_str(), file.error.as_deref(), owner));
    }
    let owners = declare(&parsed, &mut packages, &mut output);
    let mut graph = Graph::default();
    output.emit(nodes, &mut graph)?;
    for mut node in graph.nodes {
        node["sha256"] = json!(files[node["id"].as_str().unwrap()].sha256);
        put_node(db, &node)?;
    }
    let mut keys = Vec::new();
    if incremental {
        // Stable keys keep incoming edges from untouched packages valid.
        let mut old = HashMap::new();
        for path in paths {
            let mut stmt =
                db.prepare_cached("SELECT key,data FROM symbols WHERE file=? ORDER BY key")?;
            let rows =
                stmt.query_map([path], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?)))?;
            let old_symbols = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            let fresh = graph
                .symbols
                .iter()
                .filter(|s| s["file"].as_str() == Some(path));
            if !old_symbols
                .iter()
                .map(|(_, s)| &s["id"])
                .eq(fresh.map(|s| &s["id"]))
            {
                return Ok(false);
            }
            for (key, s) in old_symbols {
                old.insert(s["id"].as_str().unwrap().to_owned(), (key, s));
            }
        }
        for symbol in &graph.symbols {
            let (key, prior) = &old[symbol["id"].as_str().unwrap()];
            if crate::storage::SEARCH_FIELDS
                .iter()
                .chain([&"parent"])
                .any(|&f| symbol[f] != prior[f])
            {
                return Ok(false);
            }
            if symbol != prior {
                db.prepare_cached("UPDATE symbols SET line=?,data=? WHERE key=?")?
                    .execute(params![symbol["line"].as_u64(), symbol, key])?;
            }
            keys.push(*key);
        }
        if crate::storage::count(db, "SELECT count(*) FROM packages WHERE dir=?", [directory])?
            != names.len()
        {
            return Ok(false);
        }
    } else {
        for symbol in &graph.symbols {
            keys.push(put_symbol(db, symbol)?);
        }
    }
    let roots: HashMap<_, _> = parsed.iter().map(|f| (f.path, keys[f.owner])).collect();
    for (f, owners) in parsed.iter().zip(owners) {
        let owners: Vec<_> = owners.into_iter().map(|key| key.map(|k| keys[k])).collect();
        db.prepare_cached("INSERT OR REPLACE INTO go_owners VALUES(?,?)")?
            .execute(params![f.path, postcard::to_allocvec(&owners)?])?;
    }
    for (name, pkg) in names {
        let pkg = &packages[pkg];
        let convert = |decls: &HashMap<&str, Option<usize>>| -> HashMap<String, Option<Target>> {
            decls
                .iter()
                .map(|(&name, &symbol)| {
                    (
                        name.to_owned(),
                        symbol.map(|i| {
                            let symbol = &graph.symbols[i];
                            let kind = symbol["kind"].as_str().unwrap();
                            Target {
                                key: keys[i],
                                module: roots[symbol["file"].as_str().unwrap()],
                                function: kind == "function",
                                ty: is_type(kind),
                            }
                        }),
                    )
                })
                .collect()
        };
        let exports = Exports {
            regular: convert(&pkg.declarations),
            tests: convert(&pkg.tests),
            initializers: pkg.initializers.iter().map(|&i| keys[i]).collect(),
        };
        let regular = pkg.files.iter().any(|&i| !parsed[i].is_test());
        let first = parsed[pkg.files[0]].path;
        for &i in &pkg.files {
            let path = parsed[i].path;
            if incremental {
                let old: Option<String> = db
                    .prepare_cached("SELECT first FROM go_groups WHERE path=?")?
                    .query_row([path], |r| r.get(0))
                    .optional()?;
                if old.as_deref() != Some(first) {
                    return Ok(false);
                }
            } else {
                db.prepare_cached("INSERT INTO go_groups VALUES(?,?)")?
                    .execute((path, first))?;
            }
        }
        if incremental {
            let old = db
                .prepare_cached("SELECT regular,data FROM packages WHERE dir=? AND name=?")?
                .query_row(params![directory, name], |r| {
                    Ok((r.get::<_, bool>(0)?, r.get::<_, Vec<u8>>(1)?))
                })
                .optional()?;
            let Some((prior, bytes)) = old else {
                return Ok(false);
            };
            if prior != regular || postcard::from_bytes::<Exports>(&bytes)? != exports {
                return Ok(false);
            }
        } else {
            db.prepare_cached("INSERT INTO packages VALUES(?,?,?,?)")?
                .execute(params![
                    directory,
                    name,
                    regular,
                    postcard::to_allocvec(&exports)?
                ])?;
        }
    }
    Ok(true)
}

fn resolve_directory(
    db: &Connection,
    modules: &Modules<'_>,
    directory: &str,
    paths: Vec<String>,
    edits: Option<&[String]>,
) -> Result<()> {
    let mut packages: HashMap<String, Option<(String, Exports)>> = HashMap::new();
    for path in paths {
        if let Some(edits) = edits {
            if edits.binary_search(&path).is_err() {
                continue;
            }
            db.prepare_cached("DELETE FROM sites WHERE edge IN (SELECT r.key FROM symbols s JOIN refs r ON r.src=s.key WHERE s.file=?)")?.execute([&path])?;
            db.prepare_cached(
                "DELETE FROM refs WHERE src IN (SELECT key FROM symbols WHERE file=?)",
            )?
            .execute([&path])?;
            db.prepare_cached("DELETE FROM imports WHERE src=?")?
                .execute([&path])?;
        }
        let source = crate::storage::load_go(db, &path)?;
        let Some(facts) = source.go.as_ref() else {
            continue;
        };
        let text = |span: &Range<usize>| &source.text[span.clone()];
        let Some(name) = facts.package.as_ref().map(text) else {
            continue;
        };
        let module: i64 = db
            .prepare_cached("SELECT key FROM symbols WHERE id=?")?
            .query_row([&path], |r| r.get(0))?;
        let owners: Vec<u8> = db
            .prepare_cached("SELECT data FROM go_owners WHERE path=?")?
            .query_row([&path], |r| r.get(0))?;
        let owners: Vec<Option<i64>> = postcard::from_bytes(&owners)?;
        let own: Vec<u8> = db
            .prepare_cached("SELECT data FROM packages WHERE dir=? AND name=?")?
            .query_row(params![directory, name], |r| r.get(0))?;
        let own: Exports = postcard::from_bytes(&own)?;
        let mut aliases = HashMap::new();
        let mut links: BTreeMap<(i64, i64, &str), BTreeSet<usize>> = BTreeMap::new();
        let mut dependencies: BTreeMap<i64, BTreeSet<usize>> = BTreeMap::new();
        for import in &facts.imports {
            let Some(imported) = import_path(text(&import.path)) else {
                continue;
            };
            let target = modules
                .owning(directory)
                .and_then(|m| modules.resolve(m, imported));
            if let Some(dir) = &target
                && !packages.contains_key(dir)
            {
                let entry=db.prepare_cached("SELECT name,data FROM packages WHERE dir=? AND regular GROUP BY dir HAVING count(*)=1")?
                        .query_row([dir],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Vec<u8>>(1)?))).optional()?;
                let entry = entry
                    .map(|(n, bytes)| postcard::from_bytes(&bytes).map(|e| (n, e)))
                    .transpose()?;
                packages.insert(dir.clone(), entry);
            }
            let exported = target
                .as_ref()
                .and_then(|d| packages.get(d))
                .and_then(Option::as_ref);
            if let Some((_, pkg)) = exported {
                for &init in &pkg.initializers {
                    dependencies.entry(init).or_default().insert(import.line);
                }
            }
            let alias = import
                .alias
                .as_ref()
                .map(text)
                .or_else(|| exported.map(|(n, _)| n.as_str()))
                .unwrap_or_else(|| basename(imported));
            if !matches!(alias, "_" | ".") {
                if let Some(dir) = target.filter(|_| exported.is_some()) {
                    unique(&mut aliases, alias.to_owned(), (dir, import.line));
                } else {
                    aliases.insert(alias.to_owned(), None);
                }
            }
        }
        for reference in &facts.references {
            let name = text(&reference.name);
            let (target, import) = if let Some(q) = &reference.qualifier {
                let Some((dir, line)) = aliases.get(text(q)).and_then(Option::as_ref) else {
                    continue;
                };
                (
                    packages[dir].as_ref().unwrap().1.find(name, false),
                    Some(*line),
                )
            } else if aliases.contains_key(name) {
                continue;
            } else {
                (own.find(name, path.ends_with("_test.go")), None)
            };
            let Some(target) = target else { continue };
            let kind = match reference.kind {
                ReferenceKind::Type if !target.ty => continue,
                ReferenceKind::Call if target.function => "calls",
                _ => "references",
            };
            if let Some(line) = import {
                dependencies.entry(target.module).or_default().insert(line);
            }
            let owner = reference.owner.and_then(|i| owners[i]).unwrap_or(module);
            links
                .entry((owner, target.key, kind))
                .or_default()
                .insert(reference.line);
        }
        for (dst, lines) in dependencies {
            links
                .entry((module, dst, "imports"))
                .or_default()
                .extend(&lines);
            if dst != module {
                let peer: String = db
                    .prepare_cached("SELECT id FROM symbols WHERE key=?")?
                    .query_row([dst], |r| r.get(0))?;
                let edge = json!({"importer":path,"dependency":peer,"lines":lines});
                db.prepare_cached("INSERT INTO imports VALUES(?,?,?)")?
                    .execute(params![path, peer, edge])?;
            }
        }
        for ((src, dst, kind), lines) in links {
            let lines = lines.into_iter().map(Value::from).collect::<Vec<_>>();
            put_edge(db, src, dst, kind, &lines)?;
        }
    }
    Ok(())
}

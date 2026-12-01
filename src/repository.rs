use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;

use crate::storage::{self, Index};
use cap_std::{ambient_authority, fs::Dir};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::source::{Language, Parsers};

use crate::Graph;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Changes {
    pub(crate) added: Vec<String>,
    pub(crate) modified: Vec<String>,
    pub(crate) removed: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) repository: String,
    pub(crate) revision: u64,
    pub(crate) scanned_at: String,
    pub(crate) index: Option<Index>,
    pub(crate) changes: Arc<Changes>,
}

impl Snapshot {
    pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
        self.index
            .as_ref()
            .expect("scan before querying the index")
            .read()
    }
    pub(crate) fn matches_worktree(&self, root: &Path) -> anyhow::Result<bool> {
        let db = self.db();
        let mut directories = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let paths = working_paths(root)?;
        let mut stamp = db.prepare("SELECT stamp FROM inputs WHERE path=?")?;
        for name in paths
            .split(|&b| b == 0)
            .filter_map(|p| std::str::from_utf8(p).ok())
        {
            if seen.contains(name) {
                continue;
            }
            let Some(current) = input_stamp(root, name, &mut directories)? else {
                continue;
            };
            let stored: Option<Vec<u8>> = stamp.query_row([name], |r| r.get(0)).optional()?;
            if stored != Some(serde_json::to_vec(&current)?) {
                return Ok(false);
            }
            seen.insert(name);
        }
        Ok(seen.len() == storage::count(&db, "SELECT count(*) FROM inputs", [])?)
    }

    pub(crate) fn metadata(&self, error: Option<&str>) -> Value {
        serde_json::json!({"schema_version":2,"repository":self.repository,"revision":self.revision,
            "scanned_at":self.scanned_at,"changes":self.changes,"scan_error":error})
    }
    pub(crate) fn export(&self, out: impl Write, error: Option<&str>) -> anyhow::Result<()> {
        let metadata = self.metadata(error);
        if let Some(index) = &self.index {
            storage::export(&index.read(), metadata, out)
        } else {
            let mut value = metadata;
            for (name, _) in storage::ARRAYS {
                value[name] = serde_json::json!([]);
            }
            Ok(serde_json::to_writer(out, &value)?)
        }
    }
}

pub struct Repository {
    pub(crate) git_root: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) directory: Dir,
    pub(crate) roots: Vec<String>,
    parsers: Parsers,
    pub(crate) index_path: PathBuf,
    materialized: OnceLock<Graph>,
    pub(crate) impact_cache: crate::impact::ImpactCache,
    snapshot: Snapshot,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    modified: i128,
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: i128,
}

fn timestamp(time: SystemTime) -> i128 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Ok(None),
            Err(error) if was_removed(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Some(Self {
            modified: timestamp(metadata.modified()?),
            size: metadata.len(),
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(windows)]
            created: timestamp(metadata.created()?),
        }))
    }
}

impl Repository {
    pub fn open(path: &Path, source_roots: &[PathBuf]) -> io::Result<Self> {
        Self::open_root(Self::worktree_root(path)?, source_roots)
    }

    pub(crate) fn worktree_root(path: &Path) -> io::Result<PathBuf> {
        let path = git(path, &["rev-parse", "--show-toplevel"])?;
        // Git adds one newline. A repository directory name can also contain newlines.
        let path = path.strip_suffix(b"\n").unwrap_or(&path);
        #[cfg(windows)]
        let path = path.strip_suffix(b"\r").unwrap_or(path);
        Ok(PathBuf::from(git_path(path)?))
    }

    pub(crate) fn open_root(git_root: PathBuf, source_roots: &[PathBuf]) -> io::Result<Self> {
        let root = fs::canonicalize(&git_root)?;
        let directory = Dir::open_ambient_dir(&root, ambient_authority())?;
        let defaults = [PathBuf::from("src"), PathBuf::from(".")];
        let roots: Vec<String> = if source_roots.is_empty() {
            &defaults
        } else {
            source_roots
        }
        .iter()
        .map(|path| resolve_source_root(&root, path))
        .collect::<io::Result<_>>()?;
        let repository = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let index_path = storage::cache_path(&root, &roots).map_err(io::Error::other)?;
        Ok(Self {
            git_root,
            root,
            directory,
            roots,
            parsers: Parsers::new(),
            index_path,
            materialized: OnceLock::new(),
            impact_cache: Default::default(),
            snapshot: Snapshot {
                repository,
                revision: 0,
                scanned_at: String::new(),
                index: None,
                changes: Arc::default(),
            },
        })
    }

    pub fn scan(&mut self) -> io::Result<bool> {
        self.refresh(None).map_err(io::Error::other)
    }

    pub(crate) fn scan_background(
        &mut self,
        on_symbols: &dyn Fn(Snapshot),
    ) -> anyhow::Result<bool> {
        // Another process may be finishing a catalog left by an interrupted run.
        if self.snapshot.index.is_none()
            && self.index_path.is_file()
            && let Ok(mut preview) = self.pinned_snapshot()
            && preview.revision == 0
        {
            preview.revision = 1;
            on_symbols(preview);
        }
        self.refresh(Some(on_symbols))
    }

    pub(crate) fn has_published_graph(&self) -> bool {
        rusqlite::Connection::open_with_flags(
            &self.index_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .and_then(|db| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM publication WHERE revision>0)",
                [],
                |r| r.get(0),
            )
        })
        .unwrap_or(false)
    }

    pub(crate) fn reopen(&self) -> io::Result<Self> {
        Self::open(
            &self.git_root,
            &self.roots.iter().map(PathBuf::from).collect::<Vec<_>>(),
        )
    }

    fn refresh(&mut self, on_symbols: Option<&dyn Fn(Snapshot)>) -> anyhow::Result<bool> {
        let mut writer = storage::writer(&self.index_path)?;
        let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A process can exit after the symbol checkpoint. Any writer can finish
        // that immutable input set before reconciling subsequent worktree edits.
        finish_pending_graph(&tx, &self.roots)?;
        let previous: u64 = tx
            .query_row("SELECT revision FROM publication", [], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        let mut old = tx
            .prepare("SELECT path,stamp,digest,lang FROM inputs")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
        let paths = self.working_paths()?;
        let paths = paths
            .split(|&b| b == 0)
            .filter_map(|p| std::str::from_utf8(p).ok())
            .collect::<BTreeSet<_>>();
        let mut changes = Changes::default();
        let mut manifests_changed = false;
        let mut directories = BTreeMap::new();
        let mut cold_files = Vec::new();
        for name in paths {
            let Some(stamp) = input_stamp(&self.root, name, &mut directories)? else {
                continue;
            };
            let stamp = serde_json::to_vec(&stamp)?;
            if old.get(name).is_some_and(|v| v.0 == stamp) {
                old.remove(name);
                continue;
            }
            if previous == 0 {
                cold_files.push((name, stamp));
                continue;
            }
            let Some(bytes) = self.read_source(Path::new(name))? else {
                continue;
            };
            let digest = storage::store_content(&tx, name, &bytes, &mut self.parsers)?;
            let group = Language::for_path(name).map_or("manifest", Language::name);
            tx.prepare_cached("INSERT OR REPLACE INTO inputs VALUES(?,?,?,?)")?
                .execute(params![name, digest, group, stamp])?;
            let prior = old.remove(name);
            if prior.as_ref().is_some_and(|v| v.1 == digest) {
                continue;
            }
            if is_go_manifest(name) {
                manifests_changed = true;
            } else if prior.is_some() {
                changes.modified.push(name.to_owned());
            } else {
                changes.added.push(name.to_owned());
            }
        }
        if !cold_files.is_empty() {
            self.parse_cold_files(&tx, &cold_files, &mut changes)?;
        }
        for (name, (_, _, lang)) in old {
            tx.prepare_cached("DELETE FROM inputs WHERE path=?")?
                .execute([&name])?;
            if lang == "manifest" {
                manifests_changed = true;
            } else {
                changes.removed.push(name);
            }
        }
        let changed = previous == 0
            || manifests_changed
            || !changes.added.is_empty()
            || !changes.modified.is_empty()
            || !changes.removed.is_empty();
        if changed {
            let local = previous != 0
                && !manifests_changed
                && changes.added.is_empty()
                && changes.removed.is_empty()
                && changes
                    .modified
                    .iter()
                    .all(|p| Language::for_path(p) == Some(Language::Go));
            let checkpoint = previous == 0 && on_symbols.is_some();
            if checkpoint {
                storage::declare(&tx, &self.roots)?;
            } else if !local
                || !crate::native::update_go(&tx, &storage::manifests(&tx)?, &changes.modified)?
            {
                storage::resolve(&tx, &self.roots)?;
            }
            tx.execute("DELETE FROM contents WHERE NOT EXISTS(SELECT 1 FROM inputs i WHERE i.digest=contents.digest AND i.lang=contents.lang) AND NOT EXISTS(SELECT 1 FROM base_versions v WHERE v.digest=contents.digest AND v.lang=contents.lang)",[])?;
            let date = OffsetDateTime::now_utc()
                .replace_nanosecond(0)?
                .format(&Rfc3339)?;
            tx.execute("DELETE FROM publication", [])?;
            tx.execute(
                "INSERT INTO publication VALUES(?,?,?)",
                params![
                    if checkpoint { 0 } else { previous + 1 },
                    date,
                    serde_json::to_string(&changes)?
                ],
            )?;
        }
        tx.commit()?;
        if previous == 0
            && let Some(on_symbols) = on_symbols
        {
            let mut preview = self.pinned_snapshot()?;
            // Revision zero on disk marks a resumable build. Its symbols belong
            // to the first published graph, including when another writer resumes it.
            preview.revision = preview.revision.max(1);
            on_symbols(preview);
            let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            finish_pending_graph(&tx, &self.roots)?;
            tx.commit()?;
        }
        if !changed && previous == self.snapshot.revision && self.snapshot.index.is_some() {
            return Ok(false);
        }
        self.snapshot = self.pinned_snapshot()?;
        self.materialized.take();
        Ok(true)
    }

    fn pinned_snapshot(&self) -> anyhow::Result<Snapshot> {
        let (index, revision, scanned_at, changes) = Index::pin(&self.index_path, None)?;
        Ok(Snapshot {
            index: Some(index),
            revision,
            scanned_at,
            changes: Arc::new(changes),
            repository: self.snapshot.repository.clone(),
        })
    }

    fn parse_cold_files(
        &self,
        db: &rusqlite::Connection,
        jobs: &[(&str, Vec<u8>)],
        changes: &mut Changes,
    ) -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let available = std::thread::available_parallelism().map_or(1, usize::from);
        let workers = available.saturating_sub(1).clamp(1, 4).min(jobs.len());
        let next = AtomicUsize::new(0);
        let (send, recv) = std::sync::mpsc::sync_channel(workers);
        let root = &self.root;
        let directory = &self.directory;
        std::thread::scope(|scope| -> anyhow::Result<()> {
            for _ in 0..workers {
                let send = send.clone();
                let next = &next;
                scope.spawn(move || {
                    let mut parsers = Parsers::new();
                    while let Some((name, stamp)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let result = (|| -> anyhow::Result<_> {
                            let Some(mut file) =
                                open_worktree_source(root, directory, Path::new(name))?
                            else {
                                return Ok(None);
                            };
                            let mut bytes = Vec::new();
                            file.read_to_end(&mut bytes)?;
                            let digest = crate::sha256(&bytes);
                            let lang = Language::for_path(name);
                            let content =
                                storage::PreparedContent::new(lang, &bytes, &digest, &mut parsers)?;
                            Ok(Some((*name, stamp, lang, digest, bytes, content)))
                        })();
                        if send.send(result).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(send);
            for result in recv {
                let Some((name, stamp, lang, digest, bytes, content)) = result? else {
                    continue;
                };
                let group = lang.map_or("manifest", Language::name);
                content.insert(db, &digest, group, &bytes)?;
                db.prepare_cached("INSERT INTO inputs VALUES(?,?,?,?)")?
                    .execute(params![name, digest, group, stamp])?;
                if lang.is_some() {
                    changes.added.push(name.to_owned());
                }
            }
            changes.added.sort();
            Ok(())
        })
    }

    pub fn write_json(&self, writer: impl Write) -> serde_json::Result<()> {
        use serde::ser::{SerializeMap, Serializer};
        let snapshot = &self.snapshot;
        let db = snapshot.index.as_ref().map(Index::read);
        let mut serializer = serde_json::Serializer::pretty(io::BufWriter::new(writer));
        let mut map = serializer.serialize_map(Some(10))?;
        map.serialize_entry("schema_version", &2)?;
        map.serialize_entry("repository", &snapshot.repository)?;
        map.serialize_entry("revision", &snapshot.revision)?;
        map.serialize_entry("scanned_at", &snapshot.scanned_at)?;
        for (label, sql) in storage::ARRAYS {
            map.serialize_entry(label, &storage::JsonRows(db.as_deref(), sql))?;
        }
        map.serialize_entry("changes", &snapshot.changes)?;
        map.serialize_entry("scan_error", &Option::<String>::None)?;
        map.end()?;
        serializer
            .into_inner()
            .flush()
            .map_err(serde_json::Error::io)
    }

    /// Explicitly materialize the full graph for library callers that require random access.
    pub fn graph(&self) -> &Graph {
        self.materialized.get_or_init(|| {
            let Some(index) = &self.snapshot.index else {
                return Graph::default();
            };
            let db = index.read();
            let [nodes, edges, symbols, symbol_edges] = storage::ARRAYS
                .map(|(_, sql)| storage::values(&db, sql, []).expect("read published graph"));
            Graph {
                nodes,
                edges,
                symbols,
                symbol_edges,
            }
        })
    }

    pub(crate) fn release_reader(&mut self) {
        self.snapshot.index = None;
    }

    pub(crate) fn revision(&self) -> u64 {
        self.snapshot.revision
    }

    pub(crate) fn working_paths(&self) -> io::Result<Vec<u8>> {
        working_paths(&self.git_root)
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        self.snapshot.clone()
    }

    fn read_source(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let Some(mut source) = self.open_source(path)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        source
            .read_to_end(&mut bytes)
            .map_err(|error| path_error(path, error))?;
        Ok(Some(bytes))
    }

    pub(crate) fn open_source(&self, path: &Path) -> io::Result<Option<cap_std::fs::File>> {
        open_worktree_source(&self.root, &self.directory, path)
    }

    // A Git path can remain in the index after its directory was renamed.
    // Cache parent resolution for this scan only, before trusting any file stamp.
    pub(crate) fn direct_parent(
        &self,
        path: &Path,
        directories: &mut BTreeMap<PathBuf, bool>,
    ) -> io::Result<bool> {
        direct_parent(&self.root, path, directories)
    }
}

fn working_paths(root: &Path) -> io::Result<Vec<u8>> {
    git(
        root,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )
}

fn input_stamp(
    root: &Path,
    name: &str,
    directories: &mut BTreeMap<PathBuf, bool>,
) -> io::Result<Option<FileStamp>> {
    let path = Path::new(name);
    if (Language::for_path(name).is_none() && !is_go_manifest(name))
        || !direct_parent(root, path, directories)?
    {
        return Ok(None);
    }
    FileStamp::read(&root.join(path))
}

fn direct_parent(
    root: &Path,
    path: &Path,
    directories: &mut BTreeMap<PathBuf, bool>,
) -> io::Result<bool> {
    let parent = path.parent().unwrap_or(Path::new(""));
    if let Some(direct) = directories.get(parent) {
        return Ok(*direct);
    }
    let expected = root.join(parent);
    let direct = match fs::canonicalize(&expected) {
        Ok(actual) => actual == expected,
        Err(error) if was_removed(&error) => false,
        Err(error) => return Err(path_error(parent, error)),
    };
    directories.insert(parent.to_owned(), direct);
    Ok(direct)
}

fn finish_pending_graph(db: &rusqlite::Connection, roots: &[String]) -> anyhow::Result<()> {
    if storage::count(db, "SELECT count(*) FROM publication WHERE revision=0", [])? != 0 {
        storage::finish_checkpoint(db, roots)?;
        db.execute("UPDATE publication SET revision=1 WHERE revision=0", [])?;
    }
    Ok(())
}

fn open_worktree_source(
    root: &Path,
    directory: &Dir,
    path: &Path,
) -> io::Result<Option<cap_std::fs::File>> {
    if !path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Ok(None);
    }
    let absolute = root.join(path);
    // Skip symlinks, including files under a symlinked directory.
    match fs::canonicalize(&absolute) {
        Ok(resolved) if resolved != absolute => return Ok(None),
        Err(error) if was_removed(&error) => return Ok(None),
        Err(error) => return Err(path_error(path, error)),
        Ok(_) => {}
    }
    match directory.symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => return Ok(None),
        Err(error) if was_removed(&error) => return Ok(None),
        Err(error) => return Err(path_error(path, error)),
        Ok(_) => {}
    }
    // A file or directory can change between the checks and the open.
    // Open relative to the directory handle to confine the read to this working tree.
    match directory.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if was_removed(&error) => Ok(None),
        Err(error) => Err(path_error(path, error)),
    }
}

pub(crate) fn is_go_manifest(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .is_some_and(|name| name == "go.mod")
}

pub(crate) fn git_command(directory: &Path) -> Command {
    let mut command = Command::new("git");
    // A caller launched by Git may carry another worktree's selectors.
    for selector in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(selector);
    }
    command
        .arg("-C")
        .arg(directory)
        .args([
            "--no-replace-objects",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

pub(crate) fn git(directory: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let result = git_command(directory)
        .args(args)
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("cannot run git: {error}")))?;
    if result.status.success() {
        return Ok(result.stdout);
    }
    let message = String::from_utf8_lossy(&result.stderr);
    let message = message.trim();
    if message.is_empty() {
        return Err(io::Error::other(format!(
            "git {} exited with {}",
            args[0], result.status
        )));
    }
    Err(io::Error::other(message.to_owned()))
}

#[cfg(unix)]
pub(crate) fn git_path(bytes: &[u8]) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
pub(crate) fn git_path(bytes: &[u8]) -> io::Result<OsString> {
    std::str::from_utf8(bytes)
        .map(OsString::from)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

fn resolve_source_root(root: &Path, input: &Path) -> io::Result<String> {
    let path = root.join(input);
    let resolved = match fs::canonicalize(&path) {
        Ok(path) => path,
        Err(error) if was_removed(&error) => resolve_missing_path(&path),
        Err(error) => return Err(path_error(input, error)),
    };
    let relative = resolved.strip_prefix(root).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "source root lies outside the repository: {}",
                input.display()
            ),
        )
    })?;
    relative
        .to_str()
        .map(|root| root.replace(std::path::MAIN_SEPARATOR, "/"))
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "source root must be valid UTF-8"))
}

fn resolve_missing_path(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            _ => {
                resolved.push(component);
                if let Ok(existing) = fs::canonicalize(&resolved) {
                    resolved = existing;
                }
            }
        }
    }
    resolved
}

pub(crate) fn was_removed(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests;

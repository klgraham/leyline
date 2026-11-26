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
    root: PathBuf,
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
        let path = git(path, &["rev-parse", "--show-toplevel"])?;
        // Git adds one newline. A repository directory name can also contain newlines.
        let path = path.strip_suffix(b"\n").unwrap_or(&path);
        #[cfg(windows)]
        let path = path.strip_suffix(b"\r").unwrap_or(path);
        let git_root = PathBuf::from(git_path(path)?);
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
        self.refresh().map_err(io::Error::other)
    }

    fn refresh(&mut self) -> anyhow::Result<bool> {
        let mut writer = storage::writer(&self.index_path)?;
        let tx = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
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
        for name in paths {
            let manifest = is_go_manifest(name);
            if !manifest && Language::for_path(name).is_none() {
                continue;
            }
            let path = Path::new(name);
            if !self.direct_parent(path, &mut directories)? {
                continue;
            }
            let Some(stamp) = FileStamp::read(&self.root.join(path))? else {
                continue;
            };
            let stamp = serde_json::to_vec(&stamp)?;
            if old.get(name).is_some_and(|v| v.0 == stamp) {
                old.remove(name);
                continue;
            }
            let Some(bytes) = self.read_source(path)? else {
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
            if manifest {
                manifests_changed = true;
            } else if prior.is_some() {
                changes.modified.push(name.to_owned());
            } else {
                changes.added.push(name.to_owned());
            }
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
            if !local
                || !crate::native::index_go(
                    &tx,
                    &storage::manifests(&tx)?,
                    Some(&changes.modified),
                )?
            {
                // A full pass replaces any provisional rows from the local attempt.
                storage::resolve(&tx, &self.roots)?;
            }
            tx.execute("DELETE FROM contents WHERE NOT EXISTS(SELECT 1 FROM inputs i WHERE i.digest=contents.digest AND i.lang=contents.lang) AND NOT EXISTS(SELECT 1 FROM base_versions v WHERE v.digest=contents.digest AND v.lang=contents.lang)",[])?;
            let date = OffsetDateTime::now_utc()
                .replace_nanosecond(0)?
                .format(&Rfc3339)?;
            tx.execute("DELETE FROM publication", [])?;
            tx.execute(
                "INSERT INTO publication VALUES(?,?,?)",
                params![previous + 1, date, serde_json::to_string(&changes)?],
            )?;
        }
        tx.commit()?;
        if !changed && previous == self.snapshot.revision && self.snapshot.index.is_some() {
            return Ok(false);
        }
        let (index, revision, scanned_at, changes) = Index::pin(&self.index_path, None)?;
        self.snapshot.index = Some(index);
        self.snapshot.revision = revision;
        self.snapshot.scanned_at = scanned_at;
        self.snapshot.changes = Arc::new(changes);
        self.materialized.take();
        Ok(true)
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
        git(
            &self.git_root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )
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
        if !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Ok(None);
        }
        let absolute = self.root.join(path);
        // Skip symlinks, including files under a symlinked directory.
        match fs::canonicalize(&absolute) {
            Ok(resolved) if resolved != absolute => return Ok(None),
            Err(error) if was_removed(&error) => return Ok(None),
            Err(error) => return Err(path_error(path, error)),
            Ok(_) => {}
        }
        match self.directory.symlink_metadata(path) {
            Ok(metadata) if !metadata.is_file() => return Ok(None),
            Err(error) if was_removed(&error) => return Ok(None),
            Err(error) => return Err(path_error(path, error)),
            Ok(_) => {}
        }
        // A file or directory can change between the checks and the open.
        // Open relative to the directory handle to confine the read to this working tree.
        match self.directory.open(path) {
            Ok(file) => Ok(Some(file)),
            Err(error) if was_removed(&error) => Ok(None),
            Err(error) => Err(path_error(path, error)),
        }
    }

    // A Git path can remain in the index after its directory was renamed.
    // Cache parent resolution for this scan only, before trusting any file stamp.
    pub(crate) fn direct_parent(
        &self,
        path: &Path,
        directories: &mut BTreeMap<PathBuf, bool>,
    ) -> io::Result<bool> {
        let parent = path.parent().unwrap_or(Path::new(""));
        if let Some(direct) = directories.get(parent) {
            return Ok(*direct);
        }
        let expected = self.root.join(parent);
        let direct = match fs::canonicalize(&expected) {
            Ok(actual) => actual == expected,
            Err(error) if was_removed(&error) => false,
            Err(error) => return Err(path_error(parent, error)),
        };
        directories.insert(parent.to_owned(), direct);
        Ok(direct)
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

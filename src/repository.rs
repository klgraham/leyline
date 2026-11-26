use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::SystemTime;

use cap_std::{ambient_authority, fs::Dir};
use serde::Serialize;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::source::{Language, Parsers};
use crate::{Graph, SourceFile, javascript, python, sha256};

#[derive(Default, Serialize)]
pub(crate) struct Changes {
    pub(crate) added: Vec<String>,
    pub(crate) modified: Vec<String>,
    pub(crate) removed: Vec<String>,
}

#[derive(Clone, Serialize)]
pub(crate) struct Snapshot {
    pub(crate) schema_version: u32,
    pub(crate) repository: String,
    pub(crate) revision: u64,
    pub(crate) scanned_at: String,
    #[serde(flatten)]
    pub(crate) graph: Arc<Graph>,
    pub(crate) changes: Arc<Changes>,
}

#[derive(Serialize)]
pub(crate) struct SnapshotView<'a> {
    #[serde(flatten)]
    snapshot: &'a Snapshot,
    scan_error: Option<&'a str>,
}

impl Snapshot {
    pub(crate) fn view<'a>(&'a self, scan_error: Option<&'a str>) -> SnapshotView<'a> {
        SnapshotView {
            snapshot: self,
            scan_error,
        }
    }
}

pub struct Repository {
    pub(crate) git_root: PathBuf,
    root: PathBuf,
    pub(crate) directory: Dir,
    pub(crate) roots: Vec<String>,
    parsers: Parsers,
    pub(crate) files: BTreeMap<String, SourceFile>,
    pub(crate) go_manifests: BTreeMap<String, String>,
    stamps: BTreeMap<String, FileStamp>,
    pub(crate) impact_cache: crate::impact::ImpactCache,
    snapshot: Snapshot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: SystemTime,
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
            modified: metadata.modified()?,
            size: metadata.len(),
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(windows)]
            created: metadata.created()?,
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
        let roots = if source_roots.is_empty() {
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
        Ok(Self {
            git_root,
            root,
            directory,
            roots,
            parsers: Parsers::new(),
            files: BTreeMap::new(),
            go_manifests: BTreeMap::new(),
            stamps: BTreeMap::new(),
            impact_cache: Default::default(),
            snapshot: Snapshot {
                schema_version: 2,
                repository,
                revision: 0,
                scanned_at: String::new(),
                graph: Arc::default(),
                changes: Arc::default(),
            },
        })
    }

    pub fn scan(&mut self) -> io::Result<bool> {
        let paths = self.working_paths()?;
        let paths = paths
            .split(|&byte| byte == 0)
            .filter_map(|bytes| std::str::from_utf8(bytes).ok())
            .collect::<BTreeSet<_>>();
        let mut seen = BTreeSet::new();
        let mut updated = BTreeMap::new();
        let mut changes = Changes::default();
        let mut go_manifests = BTreeMap::new();
        let mut fresh_stamps = BTreeMap::new();
        let mut directories = BTreeMap::new();

        for name in paths {
            let path = Path::new(name);
            let manifest = is_go_manifest(name);
            let language = Language::for_path(name);
            if !manifest && language.is_none() {
                continue;
            }
            if !self.direct_parent(path, &mut directories)? {
                continue;
            }
            let Some(stamp) = FileStamp::read(&self.root.join(path))? else {
                continue;
            };
            if self.stamps.get(name) == Some(&stamp) {
                if manifest {
                    go_manifests.insert(name.to_owned(), self.go_manifests[name].clone());
                } else {
                    seen.insert(name);
                }
                fresh_stamps.insert(name.to_owned(), stamp);
                continue;
            }
            if manifest {
                if let Some(bytes) = self.read_source(path)? {
                    go_manifests.insert(
                        name.to_owned(),
                        String::from_utf8_lossy(&bytes).into_owned(),
                    );
                    fresh_stamps.insert(name.to_owned(), stamp);
                }
                continue;
            }
            let Some(bytes) = self.read_source(path)? else {
                continue;
            };
            fresh_stamps.insert(name.to_owned(), stamp);
            seen.insert(name);
            let digest = sha256(&bytes);
            match self.files.get(name) {
                Some(previous) if previous.sha256 == digest => continue,
                Some(_) => changes.modified.push(name.to_owned()),
                None => changes.added.push(name.to_owned()),
            }
            updated.insert(
                name.to_owned(),
                self.parsers.parse(
                    language.expect("recognized source extension"),
                    &bytes,
                    digest,
                ),
            );
        }
        changes.removed.extend(
            self.files
                .keys()
                .filter(|name| !seen.contains(name.as_str()))
                .cloned(),
        );
        self.stamps = fresh_stamps;
        if self.snapshot.revision != 0
            && updated.is_empty()
            && changes.removed.is_empty()
            && go_manifests == self.go_manifests
        {
            return Ok(false);
        }

        // Keep the last complete graph and its sources if reading any file failed.
        self.files.retain(|name, _| seen.contains(name.as_str()));
        self.files.extend(updated);
        self.go_manifests = go_manifests;
        self.snapshot.graph = Arc::new(build_graph(&self.files, &self.roots, &self.go_manifests));
        self.snapshot.changes = Arc::new(changes);
        self.snapshot.revision += 1;
        self.snapshot.scanned_at = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .expect("zero nanoseconds")
            .format(&Rfc3339)
            .expect("current time in RFC 3339 range");
        Ok(true)
    }

    pub fn write_json(&self, writer: impl Write) -> serde_json::Result<()> {
        serde_json::to_writer_pretty(writer, &self.snapshot.view(None))
    }

    pub fn graph(&self) -> &Graph {
        &self.snapshot.graph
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

    pub(crate) fn sources(&self) -> impl Iterator<Item = (&str, Option<&Arc<str>>)> {
        self.files
            .values()
            .map(|file| (file.sha256.as_str(), file.decoded_source()))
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

pub(crate) fn build_graph(
    files: &BTreeMap<String, SourceFile>,
    roots: &[String],
    go_manifests: &BTreeMap<String, String>,
) -> Graph {
    let mut graph = Graph::default();
    python::analyze(files, roots, &mut graph);
    javascript::analyze(files, &mut graph);
    crate::native::analyze(files, go_manifests, &mut graph);
    for node in &mut graph.nodes {
        let name = node["id"].as_str().expect("node ID is a source path");
        node["sha256"] = Value::String(files[name].sha256.clone());
    }
    graph
        .nodes
        .sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    graph.edges.sort_by(|left, right| {
        (left["importer"].as_str(), left["dependency"].as_str())
            .cmp(&(right["importer"].as_str(), right["dependency"].as_str()))
    });
    graph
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

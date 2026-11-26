use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use cap_std::{ambient_authority, fs::Dir};
use serde::Serialize;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::source::{Language, Parsers};
use crate::{Graph, SourceFile, javascript, python, sha256};

#[derive(Default, Serialize)]
struct Changes {
    added: Vec<String>,
    modified: Vec<String>,
    removed: Vec<String>,
}

#[derive(Serialize)]
struct Snapshot {
    schema_version: u32,
    repository: String,
    revision: u64,
    scanned_at: String,
    #[serde(flatten)]
    graph: Graph,
    changes: Changes,
}

#[derive(Serialize)]
struct SnapshotView<'a> {
    #[serde(flatten)]
    snapshot: &'a Snapshot,
    scan_error: Option<&'a str>,
}

pub struct Repository {
    git_root: PathBuf,
    root: PathBuf,
    directory: Dir,
    roots: Vec<String>,
    parsers: Parsers,
    files: BTreeMap<String, SourceFile>,
    snapshot: Snapshot,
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
            snapshot: Snapshot {
                schema_version: 2,
                repository,
                revision: 0,
                scanned_at: String::new(),
                graph: Graph::default(),
                changes: Changes::default(),
            },
        })
    }

    pub fn scan(&mut self) -> io::Result<bool> {
        let paths = git(
            &self.git_root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )?;
        let paths = paths
            .split(|&byte| byte == 0)
            .filter_map(|bytes| std::str::from_utf8(bytes).ok())
            .collect::<BTreeSet<_>>();
        let mut seen = BTreeSet::new();
        let mut updated = BTreeMap::new();
        let mut changes = Changes::default();

        for name in paths {
            let path = Path::new(name);
            let Some(language) = Language::for_path(name) else {
                continue;
            };
            let Some(bytes) = self.read_source(path)? else {
                continue;
            };
            seen.insert(name);
            let digest = sha256(&bytes);
            match self.files.get(name) {
                Some(previous) if previous.sha256 == digest => continue,
                Some(_) => changes.modified.push(name.to_owned()),
                None => changes.added.push(name.to_owned()),
            }
            updated.insert(
                name.to_owned(),
                self.parsers.parse(language, &bytes, digest),
            );
        }
        changes.removed.extend(
            self.files
                .keys()
                .filter(|name| !seen.contains(name.as_str()))
                .cloned(),
        );
        if self.snapshot.revision != 0 && updated.is_empty() && changes.removed.is_empty() {
            return Ok(false);
        }

        // Keep the last complete graph and its sources if reading any file failed.
        self.files.retain(|name, _| seen.contains(name.as_str()));
        self.files.extend(updated);
        let mut graph = Graph::default();
        python::analyze(&self.files, &self.roots, &mut graph);
        javascript::analyze(&self.files, &mut graph);
        for node in &mut graph.nodes {
            let name = node["id"].as_str().expect("node ID is a source path");
            node["sha256"] = Value::String(self.files[name].sha256.clone());
        }
        graph
            .nodes
            .sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        graph.edges.sort_by(|left, right| {
            (left["importer"].as_str(), left["dependency"].as_str())
                .cmp(&(right["importer"].as_str(), right["dependency"].as_str()))
        });
        self.snapshot.graph = graph;
        self.snapshot.changes = changes;
        self.snapshot.revision += 1;
        self.snapshot.scanned_at = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .expect("zero nanoseconds")
            .format(&Rfc3339)
            .expect("current time in RFC 3339 range");
        Ok(true)
    }

    pub fn write_json(&self, writer: impl Write) -> serde_json::Result<()> {
        serde_json::to_writer_pretty(writer, &self.view(None))
    }

    pub(crate) fn encode(&self, scan_error: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&self.view(scan_error)).expect("serializable snapshot")
    }

    pub(crate) fn sources(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.files
            .values()
            .map(|file| (file.sha256.as_str(), file.decoded_source()))
    }

    fn view<'a>(&'a self, scan_error: Option<&'a str>) -> SnapshotView<'a> {
        SnapshotView {
            snapshot: &self.snapshot,
            scan_error,
        }
    }

    fn read_source(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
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
        let mut source = match self.directory.open(path) {
            Ok(file) => file,
            Err(error) if was_removed(&error) => return Ok(None),
            Err(error) => return Err(path_error(path, error)),
        };
        let mut bytes = Vec::new();
        source
            .read_to_end(&mut bytes)
            .map_err(|error| path_error(path, error))?;
        Ok(Some(bytes))
    }
}

fn git(directory: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let result = Command::new("git")
        .arg("-C")
        .arg(directory)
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
fn git_path(bytes: &[u8]) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn git_path(bytes: &[u8]) -> io::Result<OsString> {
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

fn was_removed(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn path_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

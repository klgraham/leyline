use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use sha1::{Digest, Sha1};
use sha2::Sha256;

use super::attributes::{Attributes, CanonicalBlob, canonicalize};
use super::index::{FileStamp, Index};
use crate::Repository;
use crate::repository::{git, git_command, was_removed};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Mode {
    File,
    Executable,
    Symlink,
    Gitlink,
    Other,
}

impl Mode {
    pub(super) fn parse(mode: &[u8]) -> Self {
        match mode {
            b"100644" => Self::File,
            b"100755" => Self::Executable,
            b"120000" => Self::Symlink,
            b"160000" => Self::Gitlink,
            _ => Self::Other,
        }
    }

    pub(super) fn regular(self) -> bool {
        matches!(self, Self::File | Self::Executable)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Entry {
    pub(super) mode: Mode,
    pub(super) oid: String,
}

#[derive(PartialEq, Eq)]
pub(super) struct Entries {
    pub(super) paths: BTreeMap<String, Entry>,
    pub(super) skipped_paths: usize,
    pub(super) sparse_paths: usize,
    pub(super) transformed_paths: usize,
}

#[derive(Default)]
pub(super) struct WorkingCache {
    pub(super) index: Index,
    hashed: BTreeMap<String, (FileStamp, Entry)>,
    normalized: BTreeMap<String, (FileStamp, Option<CanonicalBlob>)>,
}

enum WorkingOrigin {
    Index,
    Disk(Option<FileStamp>),
}

pub(super) fn resolve_base(repository: &Repository, base: &str) -> io::Result<String> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot resolve Git base revision {base:?} to a commit"),
        )
    };
    if base.is_empty() || base.starts_with('-') || base.contains(['\0', '\r', '\n']) {
        return Err(invalid());
    }
    let revision = format!("{base}^{{commit}}");
    let result = git(
        &repository.git_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &revision,
        ],
    )
    .map_err(|_| invalid())?;
    object_id(result.strip_suffix(b"\n").unwrap_or(&result)).map(str::to_owned)
}

pub(super) fn object_id(bytes: &[u8]) -> io::Result<&str> {
    if matches!(bytes.len(), 40 | 64) && bytes.iter().all(u8::is_ascii_hexdigit) {
        return Ok(std::str::from_utf8(bytes).expect("ASCII object ID"));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Git object ID",
    ))
}

pub(super) fn name(bytes: &[u8]) -> Option<&str> {
    let path = std::str::from_utf8(bytes).ok()?;
    Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(path)
}

pub(super) fn base_entries(repository: &Repository, commit: &str) -> io::Result<Entries> {
    let bytes = git(
        &repository.git_root,
        &["ls-tree", "--full-tree", "-r", "-z", commit],
    )?;
    let mut entries = Entries {
        paths: BTreeMap::new(),
        skipped_paths: 0,
        sparse_paths: 0,
        transformed_paths: 0,
    };
    for row in bytes.split(|byte| *byte == 0).filter(|row| !row.is_empty()) {
        let tab = row
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Git tree entry"))?;
        let (info, path) = row.split_at(tab);
        let Some(path) = name(&path[1..]) else {
            entries.skipped_paths += 1;
            continue;
        };
        let mut fields = info.split(|byte| *byte == b' ');
        let mode = Mode::parse(fields.next().unwrap_or_default());
        let oid = object_id(fields.nth(1).unwrap_or_default())?.to_owned();
        entries.paths.insert(path.to_owned(), Entry { mode, oid });
    }
    Ok(entries)
}

pub(super) fn working_entries(
    repository: &Repository,
    base: &Entries,
    sha256: bool,
    cache: &mut WorkingCache,
) -> io::Result<Entries> {
    cache.index.refresh(repository)?;
    let paths = repository.working_paths()?;
    let paths: BTreeSet<_> = paths
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .collect();
    let mut directories = BTreeMap::new();
    let mut names = Vec::new();
    let mut skipped_paths = 0;
    for path in paths {
        let Some(path) = name(path) else {
            skipped_paths += 1;
            continue;
        };
        names.push((
            path,
            repository.direct_parent(Path::new(path), &mut directories)?,
        ));
    }
    let attr_paths: Vec<_> = names
        .iter()
        .filter(|(_, direct)| *direct)
        .map(|(path, _)| *path)
        .collect();
    let attributes = Attributes::load(repository, &attr_paths)?;
    let mut entries = Entries {
        paths: BTreeMap::new(),
        skipped_paths,
        sparse_paths: 0,
        transformed_paths: 0,
    };
    let mut hashed = BTreeMap::new();
    let mut normalized = BTreeMap::new();
    for (path, direct) in names {
        // A gitlink's commit is stored in the index even for an uninitialized submodule.
        if let Some(entry) = cache.index.gitlink(path) {
            entries.paths.insert(path.to_owned(), entry.clone());
            continue;
        }
        if !direct {
            if let Some(entry) = cache.index.sparse(path) {
                entries.sparse_paths += 1;
                entries.paths.insert(path.to_owned(), entry.clone());
            }
            continue;
        }
        let transformed = attributes.transformed(path);
        entries.transformed_paths += usize::from(transformed);
        let raw_required = transformed
            && (crate::source::Language::for_path(path).is_some()
                || crate::repository::is_go_manifest(path));
        let old = base.paths.get(path);
        if let Some((mut entry, origin)) =
            working_entry(repository, path, old, sha256, cache, raw_required)?
        {
            if let WorkingOrigin::Disk(stamp) = origin {
                if let Some(stamp) = &stamp {
                    hashed.insert(path.to_owned(), (stamp.clone(), entry.clone()));
                }
                if let Some(old) = old.filter(|old| {
                    old.mode.regular() && entry.mode.regular() && old.oid != entry.oid
                }) && let Some(force) = attributes.text_normalization(path)
                {
                    let previous = cache
                        .normalized
                        .remove(path)
                        .filter(|(before, _)| Some(before) == stamp.as_ref());
                    let canonical = match previous {
                        Some((_, result)) => result,
                        None => match repository.open_source(Path::new(path))? {
                            Some(file) => canonicalize(file, sha256)?,
                            None => None,
                        },
                    };
                    if canonical
                        .as_ref()
                        .is_some_and(|value| (force || value.automatic) && old.oid == value.oid)
                    {
                        entry.oid.clone_from(&old.oid);
                    }
                    if let Some(stamp) = stamp {
                        normalized.insert(path.to_owned(), (stamp, canonical));
                    }
                }
            }
            entries.paths.insert(path.to_owned(), entry);
        } else if let Some(entry) = cache.index.sparse(path) {
            entries.sparse_paths += 1;
            entries.paths.insert(path.to_owned(), entry.clone());
        }
    }
    cache.hashed = hashed;
    cache.normalized = normalized;
    Ok(entries)
}

fn working_entry(
    repository: &Repository,
    name: &str,
    _base: Option<&Entry>,
    sha256: bool,
    cache: &WorkingCache,
    raw_required: bool,
) -> io::Result<Option<(Entry, WorkingOrigin)>> {
    let path = Path::new(name);
    let metadata = match repository.directory.symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if was_removed(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.is_file() {
        #[cfg(unix)]
        let executable = {
            use cap_std::fs::PermissionsExt;
            metadata.permissions().mode() & 0o100 != 0
        };
        #[cfg(not(unix))]
        let executable = _base.is_some_and(|entry| entry.mode == Mode::Executable);
        let mode = if executable {
            Mode::Executable
        } else {
            Mode::File
        };
        let stamp = FileStamp::read(&metadata);
        if let Some(stamp) = stamp.as_ref() {
            if !raw_required && let Some(entry) = cache.index.verified(name, stamp, mode) {
                return Ok(Some((entry.clone(), WorkingOrigin::Index)));
            }
            if let Some((old, entry)) = cache.hashed.get(name)
                && old == stamp
                && entry.mode == mode
            {
                return Ok(Some((
                    entry.clone(),
                    WorkingOrigin::Disk(Some(stamp.clone())),
                )));
            }
        }
        let Some(file) = repository.open_source(path)? else {
            return Ok(None);
        };
        let oid = blob_hash(&file, metadata.len(), sha256)?;
        let stamp = stamp.filter(|stamp| {
            file.metadata()
                .ok()
                .and_then(|meta| FileStamp::read(&meta))
                .as_ref()
                == Some(stamp)
        });
        return Ok(Some((Entry { mode, oid }, WorkingOrigin::Disk(stamp))));
    }
    if metadata.is_symlink() {
        let value = repository.directory.read_link_contents(path)?;
        let bytes = value.as_os_str().as_encoded_bytes();
        let oid = blob_hash(bytes, bytes.len() as u64, sha256)?;
        return Ok(Some((
            Entry {
                mode: Mode::Symlink,
                oid,
            },
            WorkingOrigin::Disk(None),
        )));
    }
    Ok(None)
}

pub(crate) fn blob_hash(file: impl Read, len: u64, sha256: bool) -> io::Result<String> {
    if sha256 {
        hash_blob::<Sha256>(file, len)
    } else {
        hash_blob::<Sha1>(file, len)
    }
}

fn hash_blob<D: Digest>(mut file: impl Read, len: u64) -> io::Result<String> {
    let mut digest = D::new();
    digest.update(format!("blob {len}\0").as_bytes());
    let mut buffer = [0; 8192];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            let bytes = digest.finalize();
            return Ok(format_oid(&bytes));
        }
        digest.update(&buffer[..count]);
    }
}

pub(super) fn format_oid(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to a string");
    }
    encoded
}

pub(super) fn index_renames(
    repository: &Repository,
    commit: &str,
) -> io::Result<Vec<(String, String)>> {
    // With --cached Git compares blobs from the named commit and index.
    // It never reads or applies clean filters to working-tree content.
    let bytes = git(
        &repository.git_root,
        &[
            "diff",
            "--cached",
            "--name-status",
            "-z",
            "--diff-filter=R",
            "--find-renames",
            "-l200",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            commit,
            "--",
        ],
    )?;
    let mut fields = bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut renames = Vec::new();
    while fields.next().is_some() {
        let paths = (fields.next().and_then(name), fields.next().and_then(name));
        if let (Some(before), Some(after)) = paths {
            renames.push((before.to_owned(), after.to_owned()));
        }
    }
    Ok(renames)
}

pub(super) struct BlobReader {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl BlobReader {
    pub(super) fn new(repository: &Repository) -> io::Result<Self> {
        let mut child = git_command(&repository.git_root)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            input: BufWriter::new(child.stdin.take().expect("piped stdin")),
            output: BufReader::new(child.stdout.take().expect("piped stdout")),
            child,
        })
    }

    pub(super) fn read(&mut self, oid: &str) -> io::Result<Vec<u8>> {
        writeln!(self.input, "{oid}")?;
        self.input.flush()?;
        let mut header = String::new();
        self.output.read_line(&mut header)?;
        let mut fields = header.split_whitespace();
        let len = match (fields.next(), fields.next(), fields.next()) {
            (Some(id), Some("blob"), Some(size)) if id == oid => size.parse::<u64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot read Git blob {oid}"),
            )
        })?;
        let mut bytes = Vec::new();
        self.output.by_ref().take(len).read_to_end(&mut bytes)?;
        let mut newline = [0];
        self.output.read_exact(&mut newline)?;
        if bytes.len() as u64 != len || newline != [b'\n'] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Git blob data",
            ));
        }
        Ok(bytes)
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crate::Repository;
use crate::repository::{git, was_removed};

use super::git::{Entry, Mode, name, object_id};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileStamp {
    #[cfg(unix)]
    pub(super) changed: (i64, i64),
    #[cfg(unix)]
    pub(super) modified: (i64, i64),
    #[cfg(unix)]
    pub(super) device: u64,
    #[cfg(unix)]
    pub(super) inode: u64,
    #[cfg(unix)]
    pub(super) user: u32,
    #[cfg(unix)]
    pub(super) group: u32,
    pub(super) size: u64,
    #[cfg(not(unix))]
    modified: std::time::SystemTime,
}

impl FileStamp {
    pub(super) fn read(metadata: &cap_std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            Some(Self {
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                device: metadata.dev(),
                inode: metadata.ino(),
                user: metadata.uid(),
                group: metadata.gid(),
                size: metadata.len(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            // Without a change time, a writer can restore an earlier mtime.
            None
        }
    }
}

struct GitStat {
    changed: (u32, u32),
    modified: (u32, u32),
    device: u32,
    inode: u32,
    user: u32,
    group: u32,
    size: u32,
}

struct IndexedEntry {
    entry: Entry,
    stat: Option<GitStat>,
    sparse: bool,
}

#[derive(Default)]
pub(super) struct Index {
    stamp: Option<std::fs::Metadata>,
    entries: BTreeMap<String, IndexedEntry>,
    pub(super) generation: u64,
}

impl Index {
    pub(super) fn refresh(&mut self, repository: &Repository) -> io::Result<()> {
        let path = git(
            &repository.git_root,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        let path = crate::repository::git_path(path.strip_suffix(b"\n").unwrap_or(&path))?;
        let path = Path::new(&path);
        let before = read_metadata(path)?;
        if same_index(self.stamp.as_ref(), before.as_ref()) {
            return Ok(());
        }
        let result = git(
            &repository.git_root,
            &["ls-files", "--stage", "--debug", "-z"],
        )?;
        let after = read_metadata(path)?;
        self.generation = self.generation.wrapping_add(1);
        if same_index(before.as_ref(), after.as_ref()) {
            let entries = parse_entries(&result);
            self.stamp = after.filter(|_| entries.is_some());
            self.entries = entries.unwrap_or_default();
        } else {
            self.stamp = None;
            self.entries.clear();
        }
        Ok(())
    }

    pub(super) fn verified(&self, path: &str, stamp: &FileStamp, mode: Mode) -> Option<&Entry> {
        let indexed = self.entries.get(path)?;
        let stat = indexed.stat.as_ref()?;
        (mode == indexed.entry.mode && same_file(stat, stamp, self.stamp.as_ref()?))
            .then_some(&indexed.entry)
    }

    pub(super) fn gitlink(&self, path: &str) -> Option<&Entry> {
        let indexed = self.entries.get(path)?;
        (indexed.entry.mode == Mode::Gitlink).then_some(&indexed.entry)
    }

    pub(super) fn sparse(&self, path: &str) -> Option<&Entry> {
        let indexed = self.entries.get(path)?;
        indexed.sparse.then_some(&indexed.entry)
    }
}

fn read_metadata(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if was_removed(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn same_index(before: Option<&std::fs::Metadata>, after: Option<&std::fs::Metadata>) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.zip(after).is_some_and(|(before, after)| {
            before.dev() == after.dev()
                && before.ino() == after.ino()
                && before.len() == after.len()
                && (before.mtime(), before.mtime_nsec()) == (after.mtime(), after.mtime_nsec())
                && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
        })
    }
    #[cfg(not(unix))]
    {
        before.zip(after).is_some_and(|(before, after)| {
            before.len() == after.len()
                && before
                    .modified()
                    .ok()
                    .zip(after.modified().ok())
                    .is_some_and(|(a, b)| a == b)
                && before
                    .created()
                    .ok()
                    .zip(after.created().ok())
                    .is_some_and(|(a, b)| a == b)
        })
    }
}

fn same_file(stat: &GitStat, stamp: &FileStamp, index: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Match every Git stat field irrespective of the user's core.checkStat and
        // core.trustctime settings. Racy timestamps always require byte verification.
        stamp.modified < (index.mtime(), index.mtime_nsec())
            && stat.changed == (stamp.changed.0 as u32, stamp.changed.1 as u32)
            && stat.modified == (stamp.modified.0 as u32, stamp.modified.1 as u32)
            && stat.device == stamp.device as u32
            && stat.inode == stamp.inode as u32
            && stat.user == stamp.user
            && stat.group == stamp.group
            && u64::from(stat.size) == stamp.size
    }
    #[cfg(not(unix))]
    {
        let _ = (stat, stamp, index);
        false
    }
}

fn parse_entries(mut input: &[u8]) -> Option<BTreeMap<String, IndexedEntry>> {
    let mut entries = BTreeMap::new();
    while !input.is_empty() {
        let row = take_field(&mut input, 0)?;
        let tab = row.iter().position(|byte| *byte == b'\t')?;
        let metadata = std::str::from_utf8(&row[..tab]).ok()?;
        let names = name(&row[tab + 1..]);
        let mut fields = metadata.split_whitespace();
        let mode = Mode::parse(fields.next()?.as_bytes());
        let oid = object_id(fields.next()?.as_bytes()).ok()?;
        let stage = fields.next()?;
        let changed = take_field(&mut input, b'\n')?;
        let modified = take_field(&mut input, b'\n')?;
        let device = take_field(&mut input, b'\n')?;
        let user = take_field(&mut input, b'\n')?;
        let size = take_field(&mut input, b'\n')?;
        if stage != "0" {
            continue;
        }
        let (Some(path), Ok((size_value, flags))) =
            (names, debug_fields(size, "  size: ", "\tflags: "))
        else {
            continue;
        };
        let flags = u32::from_str_radix(flags, 16).ok()?;
        let stat = (|| {
            let (c_secs, c_nsecs) = debug_fields(changed, "  ctime: ", ":").ok()?;
            let (m_secs, m_nsecs) = debug_fields(modified, "  mtime: ", ":").ok()?;
            let (device, inode) = debug_fields(device, "  dev: ", "\tino: ").ok()?;
            let (user, group) = debug_fields(user, "  uid: ", "\tgid: ").ok()?;
            Some(GitStat {
                changed: (c_secs.parse().ok()?, c_nsecs.parse().ok()?),
                modified: (m_secs.parse().ok()?, m_nsecs.parse().ok()?),
                device: device.parse().ok()?,
                inode: inode.parse().ok()?,
                user: user.parse().ok()?,
                group: group.parse().ok()?,
                size: size_value.parse().ok()?,
            })
        })();
        entries.insert(
            path.to_owned(),
            IndexedEntry {
                entry: Entry {
                    mode,
                    oid: oid.to_owned(),
                },
                stat,
                sparse: flags & (1 << 30) != 0,
            },
        );
    }
    Some(entries)
}

fn take_field<'a>(input: &mut &'a [u8], delimiter: u8) -> Option<&'a [u8]> {
    let end = input.iter().position(|byte| *byte == delimiter)?;
    let field = &input[..end];
    *input = &input[end + 1..];
    Some(field)
}

fn debug_fields<'a>(
    line: &'a [u8],
    prefix: &str,
    separator: &str,
) -> Result<(&'a str, &'a str), ()> {
    std::str::from_utf8(line)
        .ok()
        .and_then(|line| line.strip_prefix(prefix))
        .and_then(|line| line.split_once(separator))
        .ok_or(())
}

use std::collections::BTreeMap;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::process::Stdio;

use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::Repository;
use crate::repository::{git, git_command};

use super::git::{format_oid, name};

#[derive(Clone, Copy, Default)]
enum Text {
    #[default]
    Unspecified,
    Raw,
    Auto,
    Forced,
}

#[derive(Default)]
struct Rule {
    text: Text,
    legacy: Text,
    eol: bool,
    transformed: bool,
}

pub(super) struct Attributes {
    worktree: BTreeMap<String, Rule>,
    index: BTreeMap<String, Rule>,
    autocrlf: bool,
}

impl Attributes {
    pub(super) fn load(repository: &Repository, paths: &[&str]) -> io::Result<Self> {
        let worktree = read_attributes(repository, paths, false)?;
        let index = read_attributes(repository, paths, true)?;
        let autocrlf = git(&repository.git_root, &["config", "--get", "core.autocrlf"])
            .ok()
            .is_some_and(|value| {
                matches!(
                    String::from_utf8_lossy(&value)
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "" | "true" | "yes" | "on" | "1" | "input"
                )
            });
        Ok(Self {
            worktree,
            index,
            autocrlf,
        })
    }

    pub(super) fn transformed(&self, path: &str) -> bool {
        self.worktree.get(path).is_some_and(|rule| rule.transformed)
            || self.index.get(path).is_some_and(|rule| rule.transformed)
    }

    pub(super) fn text_normalization(&self, path: &str) -> Option<bool> {
        if self.transformed(path) {
            return None;
        }
        let default = self.autocrlf.then_some(false);
        let Some(rule) = self.worktree.get(path) else {
            return default;
        };
        let text = match rule.text {
            Text::Unspecified => rule.legacy,
            text => text,
        };
        match text {
            Text::Raw => None,
            Text::Forced => Some(true),
            Text::Auto => Some(false),
            Text::Unspecified if rule.eol => Some(true),
            Text::Unspecified => default,
        }
    }
}

fn read_attributes(
    repository: &Repository,
    paths: &[&str],
    cached: bool,
) -> io::Result<BTreeMap<String, Rule>> {
    let mut command = git_command(&repository.git_root);
    command.args(["check-attr", "-z", "--stdin", "--all"]);
    if cached {
        command.arg("--cached");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = BufWriter::new(child.stdin.take().expect("piped stdin"));
    let output = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> io::Result<()> {
            for path in paths {
                input.write_all(path.as_bytes())?;
                input.write_all(&[0])?;
            }
            input.flush()
        });
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "cannot read Git attributes: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        writer.join().expect("Git attribute input writer")?;
        Ok(output)
    })?;
    let mut attributes = BTreeMap::<String, Rule>::new();
    let mut rows = output.stdout.split(|byte| *byte == 0);
    while let (Some(path), Some(key), Some(value)) = (rows.next(), rows.next(), rows.next()) {
        let Some(path) = name(path) else { continue };
        match key {
            b"filter" | b"working-tree-encoding" | b"ident" if value != b"unset" => {
                attributes.entry(path.to_owned()).or_default().transformed = true;
            }
            b"text" => {
                attributes.entry(path.to_owned()).or_default().text = match value {
                    b"unset" => Text::Raw,
                    b"set" => Text::Forced,
                    b"auto" => Text::Auto,
                    _ => Text::Unspecified,
                };
            }
            b"crlf" => {
                attributes.entry(path.to_owned()).or_default().legacy = match value {
                    b"unset" => Text::Raw,
                    b"set" | b"input" => Text::Forced,
                    _ => Text::Unspecified,
                };
            }
            b"eol" => {
                attributes.entry(path.to_owned()).or_default().eol =
                    matches!(value, b"lf" | b"crlf");
            }
            _ => {}
        }
    }
    Ok(attributes)
}

pub(super) struct CanonicalBlob {
    pub(super) oid: String,
    pub(super) automatic: bool,
}

pub(super) fn canonicalize(
    mut file: impl Read + Seek,
    sha256: bool,
) -> io::Result<Option<CanonicalBlob>> {
    let mut buffer = [0; 8192];
    let mut len = 0u64;
    let mut crlf = 0u64;
    let mut followed_cr = false;
    let mut no_bare_cr_or_nul = true;
    let mut printable = 0u64;
    let mut nonprintable = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        len += count as u64;
        for &byte in &buffer[..count] {
            if followed_cr && byte == b'\n' {
                crlf += 1;
            } else if followed_cr || byte == 0 {
                no_bare_cr_or_nul = false;
            }
            followed_cr = byte == b'\r';
            match byte {
                b'\r' | b'\n' => {}
                b'\x08' | b'\x09' | b'\x0c' | b'\x1b' | 32..=126 | 128..=255 => printable += 1,
                _ => nonprintable += 1,
            }
        }
    }
    if crlf == 0 {
        return Ok(None);
    }
    file.rewind()?;
    let oid = if sha256 {
        normalized::<Sha256>(file, len - crlf)?
    } else {
        normalized::<Sha1>(file, len - crlf)?
    };
    Ok(Some(CanonicalBlob {
        oid,
        automatic: no_bare_cr_or_nul && !followed_cr && nonprintable <= printable >> 7,
    }))
}

fn normalized<D: Digest>(mut file: impl Read, len: u64) -> io::Result<String> {
    let mut digest = D::new();
    digest.update(format!("blob {len}\0").as_bytes());
    let mut input = [0; 8192];
    let mut output = [0; 8193];
    let mut followed_cr = false;
    loop {
        let count = file.read(&mut input)?;
        if count == 0 {
            break;
        }
        let mut written = 0;
        for &byte in &input[..count] {
            if followed_cr && byte != b'\n' {
                output[written] = b'\r';
                written += 1;
            }
            followed_cr = byte == b'\r';
            if !followed_cr {
                output[written] = byte;
                written += 1;
            }
        }
        digest.update(&output[..written]);
    }
    if followed_cr {
        digest.update(b"\r");
    }
    Ok(format_oid(&digest.finalize()))
}

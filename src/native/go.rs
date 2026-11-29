use super::*;

mod facts;

pub(crate) use facts::GoFile;
use facts::{Declaration, Parent, ReferenceKind};

#[derive(Clone, Copy)]
pub(super) struct ParsedFile<'a> {
    path: &'a str,
    text: &'a str,
    facts: &'a GoFile,
    pub(super) owner: SymbolId,
}

impl<'a> ParsedFile<'a> {
    pub(super) fn new(
        path: &'a str,
        text: &'a str,
        facts: &'a GoFile,
        output: &mut Output<'a>,
    ) -> Self {
        let owner = output.define(
            path,
            None,
            Description {
                name: path,
                segment: None,
                kind: "module",
                location: &facts.location,
                signature: "",
                docstring: Cow::Borrowed(""),
            },
        );
        Self {
            path,
            text,
            facts,
            owner,
        }
    }

    fn text(self, span: &Range<usize>) -> &'a str {
        &self.text[span.clone()]
    }

    fn define(
        self,
        declaration: &'a Declaration,
        parent: SymbolId,
        output: &mut Output<'a>,
    ) -> SymbolId {
        output.define(
            self.path,
            Some(parent),
            Description {
                name: self.text(&declaration.name),
                segment: None,
                kind: declaration.kind.label(),
                location: &declaration.location,
                signature: self.text(&declaration.location.signature).trim(),
                docstring: Cow::Borrowed(&declaration.docstring),
            },
        )
    }

    fn is_test(self) -> bool {
        self.path.ends_with("_test.go")
    }
}

#[derive(Default)]
struct Package<'a> {
    files: Vec<usize>,
    declarations: HashMap<&'a str, Option<SymbolId>>,
    tests: HashMap<&'a str, Option<SymbolId>>,
    initializers: Vec<SymbolId>,
}

impl Package<'_> {
    fn find(&self, name: &str, include_tests: bool) -> Option<SymbolId> {
        let regular = self.declarations.get(name);
        let test = include_tests.then(|| self.tests.get(name)).flatten();
        match (regular, test) {
            (Some(value), None) | (None, Some(value)) => *value,
            _ => None,
        }
    }
}

fn is_type(kind: &str) -> bool {
    matches!(kind, "struct" | "interface" | "type")
}

struct Modules<'a> {
    by_dir: HashMap<&'a str, Option<Module<'a>>>,
}

struct Module<'a> {
    root: &'a str,
    name: &'a str,
    replacements: HashMap<&'a str, Option<String>>,
}

impl<'a> Modules<'a> {
    fn new(manifests: &'a BTreeMap<String, String>) -> Self {
        let by_dir = manifests
            .iter()
            .map(|(path, text)| {
                let root = dir(path);
                let module = module_name(text).map(|name| Module {
                    root,
                    name,
                    replacements: replacements(root, text),
                });
                (root, module)
            })
            .collect();
        Self { by_dir }
    }

    fn owning(&self, mut directory: &str) -> Option<&Module<'a>> {
        loop {
            if let Some(module) = self.by_dir.get(directory) {
                // Even a malformed manifest establishes a boundary.
                return module.as_ref();
            }
            if directory.is_empty() {
                return None;
            }
            directory = dir(directory);
        }
    }

    fn resolve(&self, module: &Module<'a>, import: &str) -> Option<String> {
        let mut prefix = import;
        let root = loop {
            if prefix == module.name {
                break module.root;
            }
            if let Some(replacement) = module.replacements.get(prefix) {
                break replacement.as_deref()?;
            }
            prefix = prefix.rsplit_once('/')?.0;
        };
        let suffix = import[prefix.len()..].trim_start_matches('/');
        let package = if suffix.is_empty() {
            root.to_owned()
        } else {
            join(root, suffix)
        };
        (self.owning(&package)?.root == root).then_some(package)
    }
}

fn replacements<'a>(root: &str, manifest: &'a str) -> HashMap<&'a str, Option<String>> {
    let mut replacements = HashMap::new();
    let mut in_replace_block = false;
    for line in manifest.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        let directive = if in_replace_block {
            if line == ")" {
                in_replace_block = false;
                continue;
            }
            line
        } else {
            let Some(rest) = line
                .strip_prefix("replace")
                .filter(|rest| rest.starts_with(char::is_whitespace))
            else {
                continue;
            };
            let rest = rest.trim();
            if rest == "(" {
                in_replace_block = true;
                continue;
            }
            rest
        };
        let Some((old, new)) = directive.split_once("=>") else {
            continue;
        };
        let mut old = old.split_whitespace();
        let Some(name) = old.next() else { continue };
        let name = import_path(name).unwrap_or(name);
        let new = new.trim();
        let path = import_path(new).or_else(|| (!new.contains(char::is_whitespace)).then_some(new));
        let local = path.and_then(|path| {
            (old.next().is_none()
                && (matches!(path, "." | "..")
                    || path.starts_with("./")
                    || path.starts_with("../")))
            .then(|| relative_path(root, path))
            .flatten()
        });
        // A version-specific, external or duplicate directive leaves the target unresolved.
        if let Some(local) = local {
            unique(&mut replacements, name, local);
        } else {
            replacements.insert(name, None);
        }
    }
    replacements
}

fn module_name(manifest: &str) -> Option<&str> {
    manifest.lines().find_map(|line| {
        let line = line.split("//").next()?.trim();
        let name = line.strip_prefix("module")?;
        if !name.starts_with(char::is_whitespace) {
            return None;
        }
        let name = name.trim();
        import_path(name).or_else(|| {
            (!name.is_empty() && !name.contains(char::is_whitespace) && !name.contains(['"', '`']))
                .then_some(name)
        })
    })
}

fn import_path(literal: &str) -> Option<&str> {
    literal
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
        .or_else(|| {
            literal
                .strip_prefix('`')
                .and_then(|path| path.strip_suffix('`'))
        })
        .filter(|path| !path.contains(['\\', '\r', '\n']))
}

fn declare<'a>(
    files: &[ParsedFile<'a>],
    packages: &mut [Package<'a>],
    output: &mut Output<'a>,
) -> Vec<Vec<Option<SymbolId>>> {
    let mut owners: Vec<_> = files
        .iter()
        .map(|file| vec![None; file.facts.declarations.len()])
        .collect();
    for package in packages {
        for &id in &package.files {
            let file = files[id];
            let file_owners = &mut owners[id];
            // Importing a package evaluates its package-variable initializers,
            // including calls in files without an explicit init function.
            if !file.is_test()
                && file.facts.references.iter().any(|reference| {
                    reference.owner.is_none() && matches!(reference.kind, ReferenceKind::Call)
                })
            {
                package.initializers.push(file.owner);
            }
            let declarations = if file.is_test() {
                &mut package.tests
            } else {
                &mut package.declarations
            };
            for (index, declaration) in file.facts.declarations.iter().enumerate() {
                let parent = match declaration.parent {
                    Parent::File => file.owner,
                    Parent::Interface(index) => {
                        file_owners[index].expect("interface collected before its methods")
                    }
                    Parent::Receiver(_) => continue,
                };
                let owner = file.define(declaration, parent, output);
                file_owners[index] = Some(owner);
                if matches!(declaration.parent, Parent::File) {
                    let name = file.text(&declaration.name);
                    if name == "init" && declaration.kind.label() == "function" {
                        if !file.is_test() && package.initializers.last() != Some(&file.owner) {
                            package.initializers.push(file.owner);
                        }
                    } else {
                        unique(declarations, name, owner);
                    }
                }
            }
            for name in &file.facts.blocked {
                declarations.insert(file.text(name), None);
            }
        }

        for &id in &package.files {
            let file = files[id];
            for (index, declaration) in file.facts.declarations.iter().enumerate() {
                let Parent::Receiver(receiver) = &declaration.parent else {
                    continue;
                };
                let parent = receiver
                    .as_ref()
                    .and_then(|name| package.find(file.text(name), file.is_test()))
                    .filter(|&id| output.symbols[id].path == file.path)
                    .unwrap_or(file.owner);
                owners[id][index] = Some(file.define(declaration, parent, output));
            }
        }
    }

    owners
}
mod disk;
pub(crate) use disk::{declare_go, directory_files, resolve_go, update_go};
